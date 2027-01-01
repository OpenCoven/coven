use crate::timestamp::Rfc3339;
use crate::timestamp::UtcTime;
use std::collections::HashSet;
use std::env::VarError;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use uuid::Uuid;

mod afs;
mod afs_mount;
mod agy_stream;
mod api;
mod api_health;
mod api_response;
mod api_routes;
mod bootstrap;
mod capabilities;
mod chat_context_admission;
mod chat_workspace_policy;
mod child_descriptors;
mod claude_owner_grants;
mod claude_policy;
mod claude_read_scope;
mod claude_write_scope;
mod claude_write_scope_audit;
mod cockpit_sources;
mod config_paths;
mod control_plane;
mod coven_calls;
mod daemon;
mod dispatch;
mod encrypted_artifacts;
mod engine;
mod engine_install;
mod engine_update;
mod eval_loop;
mod eval_loop_cli;
mod event_writer;
mod execution_binding;
mod final_reply;
mod host_cli;
mod host_sync;
mod install_conflict;
#[rustfmt::skip]
mod reply_attribution;
mod adoption_gate;
mod adoption_resolution;
mod automations;
mod executor_node;
mod familiar_cli;
mod familiar_create;
mod familiar_identity;
mod familiar_mcp;
mod familiar_orders;
mod reply_attribution_routes;
mod request_adoption;
// Familiar Contract binding issuer; no production caller until the trusted
// Runtime Authority adapter (coven#857 slice 6).
mod durable_fs;
#[allow(dead_code)]
mod familiar_issuer;
mod familiar_ledger;
mod handoff;
#[doc(hidden)]
pub mod harness;
/// Public at the crate root so every adapter entrypoint shares one contract
/// vocabulary instead of re-declaring embedded runner details.
pub mod harness_contract;
mod harness_models;
mod help;
mod hub;
mod main_session;
mod main_session_compaction;
mod main_session_events;
mod main_session_notices;
mod main_session_routes;
mod main_session_start;
mod main_session_transcript;
mod maintenance_evidence;
mod maintenance_gate;
mod memory_dashboard;
mod memory_import;
mod missions_cli;
pub mod mobile_memory;
mod native_agent_experiment;
mod native_agent_store;
mod observe;
mod openclaw_repo;
mod output_format_auto;
mod parallel_protocol;
mod patch;
mod paths;
mod pc;
#[cfg(any(test, feature = "threads-test-clock"))]
mod power_loss_tests;
mod privacy;
mod project;
mod prompt_refs;
mod proposal_scheduler;
mod proposal_store;
mod pty_runner;
mod repos_config;
mod request_authority;
mod reset;
mod run_budget;
mod runtime_compatibility;
mod session_launch;
mod session_policy;
mod settings;
pub mod setup;
mod state_lock;
mod store;
mod stream_json;
mod stream_turn_state;
mod theme;
mod threads_clock;
#[doc(hidden)]
pub mod timestamp;
mod tui;
mod verification;
mod ward_audit_census;
mod ward_identity;
mod ward_probes;
// Wired into the daemon router via `POST /familiars/{id}/edits` (api.rs);
// Gate 3 staging, deterministic probes, read surfaces, and explicit
// coherence approval all compose through the Ward primitives in ward.rs.
mod ward;
mod ward_decision;
mod ward_migrate;
#[cfg(feature = "threads-test-clock")]
mod ward_power_loss_fixture;
// The coven-threads validator call site: typed authority-state gating of
// protected-surface mutations (OpenCoven/coven-threads Phase 2). Runs before
// Ward::apply on the same write path; see threads_gate.rs.
mod threads_gate;

pub(crate) use paths::coven_home_dir;

/// Internal re-exports used by split integration-test binaries in `tests/` so
/// they share the compiled `coven_cli` library target without expanding the
/// public CLI crate API.
#[doc(hidden)]
pub mod internal {
    pub use crate::api::ApiResponse;
    pub use crate::automations::capability_negotiation;
    pub use crate::automations::command_adoption;
    pub use crate::automations::contract;
    pub use crate::automations::definition;
    pub use crate::automations::leadership::{SchedulerFence, SchedulerLeadership};
    pub use crate::automations::occurrences;
    pub use crate::automations::schedule;
    pub use crate::automations::store as automations_store;
    pub use crate::automations::transition_events;
    pub mod rich_definition {
        pub fn current_view(
            conn: &rusqlite::Connection,
            automation_id: &str,
        ) -> anyhow::Result<Option<serde_json::Value>> {
            crate::automations::rich_definition::current_view(conn, automation_id)
        }
    }
    pub mod control_plane {
        pub use crate::control_plane::{capabilities, ControlActionResponse};

        pub fn route_action_no_effects(
            payload: serde_json::Value,
            conn: &rusqlite::Connection,
        ) -> (u16, ControlActionResponse) {
            crate::control_plane::route_action_with_authority(
                payload,
                conn,
                &super::NoEffectsRuntime,
                crate::automations::command_adoption::CommandAuthority::OwnerLocal,
            )
        }
    }
    pub use crate::daemon::DaemonStatus;
    pub use crate::engine::{
        resolve_from as engine_resolve_from, ENGINE_BIN_NAME, ENGINE_HARNESS_ID,
    };
    pub use crate::request_authority::RequestAuthority;
    pub use crate::store::{open_initialized_store, open_store};
    pub use crate::timestamp::parse_rfc3339;

    pub fn initialize_store(path: &std::path::Path) -> anyhow::Result<()> {
        crate::store::open_store_with_initialization_observer(path, |_| {}).map(drop)
    }

    pub fn claude_r0_read_args() -> &'static [&'static str] {
        crate::automations::runtime_envelope::CLAUDE_R0_READ.args
    }

    pub fn acquire_scheduler_leadership(
        coven_home: &std::path::Path,
        conn: &rusqlite::Connection,
        now: crate::timestamp::UtcTime,
    ) -> anyhow::Result<SchedulerLeadership> {
        SchedulerLeadership::acquire(coven_home, conn, now)
    }

    pub fn scheduler_leadership_fence(leadership: &SchedulerLeadership) -> SchedulerFence {
        leadership.fence()
    }

    struct NoEffectsRuntime;

    impl crate::api::SessionRuntime for NoEffectsRuntime {
        fn launch_session(&self, _: &crate::api::SessionLaunch) -> anyhow::Result<()> {
            panic!("request must not launch a runtime")
        }

        fn send_input(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<()> {
            panic!("request must not send runtime input")
        }

        fn kill_session(&self, _: &str) -> anyhow::Result<()> {
            panic!("request must not cancel a runtime")
        }
    }

    pub fn handle_request_no_effects_with_authority(
        method: &str,
        path: &str,
        coven_home: &std::path::Path,
        daemon: Option<DaemonStatus>,
        body: Option<&str>,
        authority: RequestAuthority,
    ) -> anyhow::Result<ApiResponse> {
        crate::api::handle_request_with_runtime_and_authority(
            method,
            path,
            coven_home,
            daemon,
            body,
            &NoEffectsRuntime,
            authority,
        )
    }
}

pub(crate) const STORE_FILE_NAME: &str = "coven.sqlite3";
const DEFAULT_SESSION_STATUS: &str = "created";
const RUNNING_SESSION_STATUS: &str = "running";
const FAILED_SESSION_STATUS: &str = "failed";
const DEFAULT_TITLE_CHARS: usize = 48;
const COVEN_CODE_ANTHROPIC_OAUTH_CLIENT_ID: &str = "COVEN_CODE_ANTHROPIC_OAUTH_CLIENT_ID";

#[derive(Parser, Debug)]
#[command(name = "coven")]
#[command(bin_name = "coven")]
#[command(about = "Run project-scoped coding agents without memorizing harness commands")]
#[command(
    long_about = "Coven runs Codex, Claude Code, GitHub Copilot CLI, and future harnesses inside a local, project-scoped session ledger. Run `coven` with no arguments to open the interactive Coven UI (requires the coven-code front-end), or pass a free-text task to plan and run it directly."
)]
#[command(help_template = help::TOP_LEVEL_HELP_TEMPLATE)]
#[command(after_help = help::TOP_LEVEL_AFTER_HELP)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[arg(
        long,
        global = true,
        value_name = "WHEN",
        value_parser = ["auto", "always", "never"],
        default_value = "auto",
        help = "Control ANSI color output; auto honors NO_COLOR and CLICOLOR_FORCE"
    )]
    color: String,
    #[arg(
        long,
        global = true,
        value_name = "APPEARANCE",
        value_parser = ["auto", "light", "dark"],
        default_value = "auto",
        help = "Palette for your terminal background; auto honors COVEN_THEME and COLORFGBG"
    )]
    theme: String,
    #[arg(
        value_name = "PROMPT",
        num_args = 0..,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        help = "Free-text task to cast when no subcommand is given: Coven plans it, asks you to confirm, then runs it in a session"
    )]
    prompt: Vec<String>,
}

impl Cli {
    fn validate(self) -> std::result::Result<Self, clap::Error> {
        if let Some(Command::Automations {
            command: AutomationsCommand::Events { stream, id, .. },
        }) = &self.command
        {
            if !automations::events_cli::valid_stream(*stream, id.as_deref()) {
                return Err(Cli::command().error(
                    clap::error::ErrorKind::ValueValidation,
                    "automations events requires a valid --id for automation, occurrence or run and no --id for feed",
                ));
            }
        }
        if let Some(Command::Memory {
            command: Some(memory_command),
            json,
        }) = &self.command
        {
            if *json {
                let mut command = Cli::command();
                let memory = command
                    .find_subcommand_mut("memory")
                    .expect("derived CLI must contain the memory command");
                return Err(memory.error(
                    clap::error::ErrorKind::ArgumentConflict,
                    "the parent argument '--json' is only valid when listing memory",
                ));
            }

            if matches!(
                memory_command,
                MemoryCommand::Import {
                    source: MemoryImportSourceArg::Native,
                    openclaw_root: Some(_),
                    ..
                }
            ) {
                let mut command = Cli::command();
                let memory = command
                    .find_subcommand_mut("memory")
                    .expect("derived CLI must contain the memory command");
                return Err(memory.error(
                    clap::error::ErrorKind::ArgumentConflict,
                    "'--openclaw-root' requires '--source openclaw'",
                ));
            }
        }
        if let Some(Command::Setup {
            verify,
            verify_only,
            report_json,
            ..
        }) = &self.command
        {
            if *verify && *verify_only {
                let mut command = Cli::command();
                let setup = command
                    .find_subcommand_mut("setup")
                    .expect("derived CLI must contain the setup command");
                return Err(setup.error(
                    clap::error::ErrorKind::ArgumentConflict,
                    "'--verify' cannot be used with '--verify-only'",
                ));
            }
            if report_json.is_some() && !verify && !verify_only {
                let mut command = Cli::command();
                let setup = command
                    .find_subcommand_mut("setup")
                    .expect("derived CLI must contain the setup command");
                return Err(setup.error(
                    clap::error::ErrorKind::MissingRequiredArgument,
                    "'--report-json' requires '--verify' or '--verify-only'",
                ));
            }
        }
        Ok(self)
    }
}

fn parse_nonempty_arg(value: &str) -> std::result::Result<String, String> {
    if value.trim().is_empty() {
        Err("value must not be empty".to_owned())
    } else {
        Ok(value.to_owned())
    }
}

fn parse_rfc3339_arg(value: &str) -> std::result::Result<String, String> {
    crate::timestamp::parse_rfc3339(value)
        .map(|_| value.to_owned())
        .map_err(|_| "value must be an RFC 3339 timestamp, such as 2027-01-04T09:00:00Z".to_owned())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum MemoryImportSourceArg {
    Native,
    Openclaw,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum DeviceScopeArg {
    MemoryRead,
    SessionMetadataRead,
    ConversationRead,
    MessageSend,
    ToolInvocationRequest,
    ToolExecutionApprove,
    SecretsRead,
    FamiliarMemoryAdmin,
    DeviceAdmin,
    IdentityAdmin,
    MemoryExport,
    IdentityExport,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum DeviceAssuranceArg {
    Possession,
    RecentUserVerification,
    FreshUserVerification,
    FreshBiometric,
    StepUp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum DeviceRevocationReasonArg {
    Ordinary,
    Lost,
    SuspectedCompromise,
    Retired,
}

impl From<DeviceScopeArg> for mobile_memory::grant::DeviceScope {
    fn from(scope: DeviceScopeArg) -> Self {
        match scope {
            DeviceScopeArg::MemoryRead => Self::MemoryRead,
            DeviceScopeArg::SessionMetadataRead => Self::SessionMetadataRead,
            DeviceScopeArg::ConversationRead => Self::ConversationRead,
            DeviceScopeArg::MessageSend => Self::MessageSend,
            DeviceScopeArg::ToolInvocationRequest => Self::ToolInvocationRequest,
            DeviceScopeArg::ToolExecutionApprove => Self::ToolExecutionApprove,
            DeviceScopeArg::SecretsRead => Self::SecretsRead,
            DeviceScopeArg::FamiliarMemoryAdmin => Self::FamiliarMemoryAdmin,
            DeviceScopeArg::DeviceAdmin => Self::DeviceAdmin,
            DeviceScopeArg::IdentityAdmin => Self::IdentityAdmin,
            DeviceScopeArg::MemoryExport => Self::MemoryExport,
            DeviceScopeArg::IdentityExport => Self::IdentityExport,
        }
    }
}

impl From<DeviceAssuranceArg> for mobile_memory::grant::AssuranceLevel {
    fn from(assurance: DeviceAssuranceArg) -> Self {
        match assurance {
            DeviceAssuranceArg::Possession => Self::Possession,
            DeviceAssuranceArg::RecentUserVerification => Self::RecentUserVerification,
            DeviceAssuranceArg::FreshUserVerification => Self::FreshUserVerification,
            DeviceAssuranceArg::FreshBiometric => Self::FreshBiometric,
            DeviceAssuranceArg::StepUp => Self::StepUp,
        }
    }
}

impl From<DeviceRevocationReasonArg> for mobile_memory::device::DeviceRevocationReason {
    fn from(reason: DeviceRevocationReasonArg) -> Self {
        match reason {
            DeviceRevocationReasonArg::Ordinary => Self::Ordinary,
            DeviceRevocationReasonArg::Lost => Self::Lost,
            DeviceRevocationReasonArg::SuspectedCompromise => Self::SuspectedCompromise,
            DeviceRevocationReasonArg::Retired => Self::Retired,
        }
    }
}

fn canonical_device_scopes(
    scopes: Vec<DeviceScopeArg>,
) -> Result<Vec<mobile_memory::grant::DeviceScope>> {
    let mut scopes: Vec<_> = scopes.into_iter().map(Into::into).collect();
    scopes.sort_unstable();
    if scopes.windows(2).any(|window| window[0] == window[1]) {
        bail!("device grant scopes must be unique");
    }
    Ok(scopes)
}

impl From<MemoryImportSourceArg> for memory_import::MemoryImportSourceKind {
    fn from(source: MemoryImportSourceArg) -> Self {
        match source {
            MemoryImportSourceArg::Native => Self::Native,
            MemoryImportSourceArg::Openclaw => Self::Openclaw,
        }
    }
}

#[derive(clap::Args, Debug)]
struct ChatWorkspaceArgs {
    #[arg(
        long,
        value_name = "FILE",
        help = "Host-owned Chat workspace policy v1; fails closed unless native enforcement can be verified"
    )]
    chat_workspace_policy_v1: Option<PathBuf>,
    #[arg(
        long,
        value_name = "DIR",
        requires = "chat_workspace_policy_v1",
        help = "Read-only staged Chat input folder, never a write grant"
    )]
    chat_input_directory: Option<PathBuf>,
}

/// The familiar a run is for and, when the run is a delegated call, who made
/// it. One boxed group: `Command::Run` is already the largest variant, and
/// three more strings inline would put it past clippy's size bound.
#[derive(clap::Args, Debug)]
struct RunFamiliars {
    #[arg(
        long,
        value_name = "ID",
        help = "Familiar id to inject as identity context (e.g. charm). The identity preamble is injected via each harness's preferred mechanism (--system-prompt flag or prompt prefix)."
    )]
    familiar: Option<String>,
    #[arg(
        long,
        value_name = "ID",
        conflicts_with = "detach",
        help = "Record this run in the Coven Calls ledger as a call from this familiar to --familiar. Coven records the call and closes it when the run ends; it does not decide who may call whom. With --stream-json, one `coven_call` event carries the call id."
    )]
    caller_familiar: Option<String>,
    #[arg(
        long,
        value_name = "ID",
        requires = "caller_familiar",
        help = "The caller's own Coven session, recorded on the call (requires --caller-familiar)"
    )]
    parent_session: Option<String>,
}

// clap parses one `Command` per process, so its size costs nothing. The
// `Run` variant crosses clippy's 200-byte gap only on Windows, where `PathBuf`
// is larger; boxing it would reshape every match for no measurable gain.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
enum Command {
    #[command(
        about = "Expose existing familiar chat through a bounded owner-local stdio MCP server"
    )]
    Mcp,
    #[command(about = "Open the interactive Coven UI (requires coven-code)")]
    Chat,
    #[command(about = "Open the interactive Coven UI")]
    Tui {
        #[arg(
            long,
            help = "Open Coven's native terminal UI without the Coven Code engine"
        )]
        native: bool,
        #[arg(
            long,
            value_name = "ORG/REPO",
            help = "Open the terminal browser, optionally at a public GitHub project (F2 for chat)"
        )]
        browser: Option<Option<coven_workspace::reader::github::Project>>,
    },
    #[command(
        about = "Check local setup and print next steps (exits 1 when a blocking problem is found)"
    )]
    Doctor {
        #[arg(
            long,
            requires = "json",
            help = "Inspect runtime and audit compatibility without initializing the store"
        )]
        compatibility: bool,
        #[arg(long, help = "Print checks as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Print a read-only runtime bootstrap snapshot without mutating state")]
    Bootstrap {
        #[arg(long, help = "Print bootstrap metadata as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Run provider-owned login with explicit consent and direct terminal access")]
    Setup {
        #[arg(value_enum, default_value_t = setup::Selector::All)]
        provider: setup::Selector,
        #[arg(
            long,
            conflicts_with = "verify_only",
            help = "After login, request separate consent for a bounded provider verification turn"
        )]
        verify: bool,
        #[arg(
            long,
            conflicts_with = "verify",
            help = "Skip login and request consent only for a bounded provider verification turn"
        )]
        verify_only: bool,
        #[arg(
            long,
            value_name = "PATH",
            help = "Atomically write a redacted verification report; the path must not exist"
        )]
        report_json: Option<PathBuf>,
    },
    #[command(about = "Report resolved configuration and state paths")]
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    #[command(about = "Generate shell completions (bash, zsh, fish, elvish, powershell)")]
    Completions {
        #[arg(help = "Shell to generate completions for")]
        shell: clap_complete::Shell,
    },
    #[command(
        name = "adapter",
        alias = "adapters",
        about = "List and diagnose harness adapters"
    )]
    Adapter {
        #[command(subcommand)]
        command: AdapterCommand,
    },
    #[command(about = "Manage the Coven engine (the interactive agent runtime)")]
    Engine {
        #[command(subcommand)]
        command: EngineCommand,
    },
    /// Reconcile a local Castle folder or run an independent peer.
    Host {
        /// Select the Castle for this operation.
        #[arg(long, global = true, default_value = "demo")]
        castle: coven_host::CastleId,
        #[command(subcommand)]
        command: host_cli::Command,
    },
    #[command(about = "Manage the local Coven daemon")]
    #[command(
        long_about = "Manage the local Coven daemon that hosts live sessions and the local socket API. `daemon start` launches the background daemon process when it is not already running; the long-running foreground server process stays internal and is not meant to be run by hand."
    )]
    #[command(after_help = "Examples:
  coven daemon start     start the daemon if it is not already running
  coven daemon status    check daemon health, pid, and socket
  coven daemon restart   restart after upgrading coven
  coven daemon stop      stop the daemon")]
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
    #[command(hide = true, name = "process-supervisor")]
    ProcessSupervisor {
        #[arg(long, value_name = "PROTOCOL")]
        protocol: String,
    },
    #[command(hide = true, name = "mobile-gateway-worker")]
    MobileGatewayWorker {
        #[arg(long)]
        protocol: String,
        #[arg(long)]
        home: PathBuf,
    },
    #[command(about = "Inspect and decide Ward proposals or migrate configuration")]
    Ward {
        #[command(subcommand)]
        command: WardCommand,
    },
    #[command(about = "Record familiar identities in the familiar ledger")]
    FamiliarLedger {
        #[command(subcommand)]
        command: familiar_cli::FamiliarCommand,
    },
    #[command(about = "Run Coven jobs on this machine for a remote hub")]
    #[command(
        long_about = "Run Coven jobs on this machine for a remote hub. These are the stateless executor-node protocol commands: a hub dispatches them over SSH or a private network, so they are normally invoked by the hub rather than typed by hand."
    )]
    Executor {
        #[command(subcommand)]
        command: ExecutorCommand,
    },
    #[command(about = "Launch a project-scoped harness session")]
    #[command(after_help = "Examples:
  coven run codex \"fix the failing tests\"            run a one-shot task in a recorded session
  coven run claude \"audit this branch\" --think       ask for deeper reasoning
  coven run copilot \"write docs\" --detach            record the session without launching
  coven run codex --continue                         resume this project's latest active session
  coven run claude \"survey\" --permission read-only   keep the harness read-only")]
    Run {
        #[arg(help = "Harness to run: codex, claude, or copilot")]
        harness: String,
        #[arg(help = "Task for the harness", required = false, num_args = 0..)]
        prompt: Vec<String>,
        #[arg(long, help = "Working directory inside the current project")]
        cwd: Option<PathBuf>,
        #[arg(long, help = "Readable title for `coven sessions`")]
        title: Option<String>,
        #[arg(
            long,
            conflicts_with = "continue_session",
            help = "Create the session record without launching the harness"
        )]
        detach: bool,
        #[arg(
            long = "continue",
            value_name = "ID",
            num_args = 0..=1,
            default_missing_value = "",
            help = "Resume session by id; omit value to resume the latest active session for this project"
        )]
        continue_session: Option<String>,
        #[arg(
            long,
            value_delimiter = ',',
            help = "Comma-separated labels for the new session (ignored when resuming)"
        )]
        labels: Vec<String>,
        #[arg(
            long,
            value_parser = ["private", "workspace", "shared"],
            help = "Visibility for the new session: private (default), workspace, shared (ignored when resuming)"
        )]
        visibility: Option<String>,
        #[arg(long, help = "Archive the session after the run completes")]
        archive: bool,
        #[command(flatten)]
        familiars: Box<RunFamiliars>,
        #[arg(
            long,
            value_name = "FILE",
            help = "Explicit ordinary-chat context intent JSON (fails closed until trusted authority and adapter qualification are available)"
        )]
        context_admission: Option<PathBuf>,
        #[arg(
            long,
            value_name = "ID",
            help = "Model to run the harness on. Accepts a provider-qualified id (e.g. openai/gpt-5.5, anthropic/claude-...). Each adapter declares whether to strip the first provider/ segment (`strip_provider`, the legacy default) or preserve the full id (`preserve`). Adapters that declare no model mechanism warn and continue. Echoed back unchanged in the stream-json system.init `model` field."
        )]
        model: Option<String>,
        #[arg(
            long,
            help = "Request deeper reasoning when the harness supports it. Unsupported harnesses warn and continue."
        )]
        think: bool,
        #[arg(
            long,
            value_name = "LEVEL",
            value_parser = ["fast", "balanced", "thorough"],
            help = "Latency/reasoning hint: fast, balanced, or thorough. Unsupported harnesses warn and continue."
        )]
        speed: Option<String>,
        #[arg(
            long,
            help = "Turn on Claude Code's fast mode: the same model, quicker, at a higher price. Separate from --speed. Applies to runs without a terminal; unsupported harnesses warn and continue."
        )]
        fast_mode: bool,
        #[arg(
            long,
            value_name = "N",
            help = "Positive finite model-round budget; requires a declared adapter and negotiated engine run-budget v1"
        )]
        max_turns: Option<std::num::NonZeroU32>,
        #[arg(
            long,
            help = "Bypass the stat-validated engine capability cache for this run"
        )]
        no_cache: bool,
        #[arg(
            long,
            value_name = "MODE",
            value_parser = ["full", "read-only"],
            help = "Sandbox/permission policy for the harness: full (default) or read-only. Maps to each harness's native flag (codex --sandbox, claude --permission-mode). Harnesses with no sandbox mechanism warn and continue."
        )]
        permission: Option<String>,
        #[arg(
            long = "add-dir",
            value_name = "DIR",
            help = "Additional directory the harness may access beyond its cwd; repeat the flag for multiple directories. Maps to each harness's native trust flag (codex/claude/copilot/coven-code --add-dir). Harnesses with no add-dir mechanism warn and continue."
        )]
        add_dir: Vec<String>,
        #[arg(
            long,
            value_name = "FILE",
            help = "Explicit Claude scoped-write v1 authority document; requires a qualified Claude streamed profile, and cannot be combined with --permission or --add-dir"
        )]
        write_scope: Option<PathBuf>,
        #[command(flatten)]
        chat_workspace: Box<ChatWorkspaceArgs>,
        #[arg(
            long,
            help = "Emit JSONL events on stdout (system.init / user / assistant / tool_result / result)"
        )]
        stream_json: bool,
        #[arg(
            long,
            requires = "stream_json",
            help = "Read JSONL user messages from stdin (stream-capable harnesses only; requires --stream-json)"
        )]
        stream_json_input: bool,
        /// Retain only a confirmed, redacted final assistant reply from this one native stream query.
        #[arg(long, requires = "stream_json", conflicts_with_all = ["stream_json_input", "detach"])]
        retain_final_reply: bool,
    },
    #[command(about = "List or search recent Coven sessions", alias = "session")]
    #[command(after_help = "Examples:
  coven sessions                        browse sessions in the interactive browser
  coven sessions --all --plain          list every session, archived included, as a table
  coven sessions search \"auth OR jwt\"   full-text search recorded events
  coven sessions show <id>              show one session's record
  coven sessions log <id>               print a session's log lines without attaching")]
    Sessions {
        #[command(subcommand)]
        command: Option<SessionsCommand>,
        #[arg(long, help = "Include archived sessions (list mode only)")]
        all: bool,
        #[arg(long, conflicts_with_all = ["plain", "json"], help = "Open the interactive session action browser")]
        manage: bool,
        #[arg(long, conflicts_with_all = ["manage", "json"], help = "Print a plain table instead of the session browser")]
        plain: bool,
        #[arg(long, conflicts_with_all = ["manage", "plain"], help = "Print sessions as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Manage local log retention")]
    Logs {
        #[command(subcommand)]
        command: LogsCommand,
    },
    #[command(about = "Repair and compact the local Coven session store")]
    Vacuum,
    #[command(about = "Preview or recoverably reset selected local Coven state")]
    #[command(
        long_about = "Preview or recoverably reset selected categories of state beneath COVEN_HOME. A preview is the default. After the daemon and other active Coven commands are stopped, --apply moves only explicitly selected local state into COVEN_HOME/reset-backups/; it never deletes project directories, contacts GitHub, or revokes external credentials."
    )]
    #[command(after_help = "Examples:
  coven reset --list-features
  coven reset --feature familiars
  coven reset --feature projects --feature github --apply
  coven reset --all --apply")]
    Reset {
        #[arg(
            long,
            value_name = "NAME",
            help = "Local state category to reset; repeat for multiple categories"
        )]
        feature: Vec<String>,
        #[arg(
            long,
            help = "Reset every explicitly registered local state category; requires --apply"
        )]
        all: bool,
        #[arg(
            long,
            help = "List reset categories, affected local state classes, sensitivity, and warnings"
        )]
        list_features: bool,
        #[arg(
            long,
            conflicts_with = "dry_run",
            help = "Move selected local state into a recoverable COVEN_HOME/reset-backups/ backup"
        )]
        apply: bool,
        #[arg(
            long,
            conflicts_with = "apply",
            help = "Explicitly request the default non-mutating preview"
        )]
        dry_run: bool,
        #[arg(
            long,
            help = "Emit the reset plan or result as JSON without state contents"
        )]
        json: bool,
    },
    #[command(
        about = "Create, list, diagnose, and prune Coven worktrees",
        alias = "worktree",
        alias = "worktrees"
    )]
    #[command(after_help = "Examples:
  coven wt fix/output-polish           create or re-enter a worktree for the branch
  cd \"$(coven wt fix/output-polish)\"   the printed path is made for command substitution
  coven wt --list                      list worktrees with claim and dirty state
  coven wt --doctor                    check protocol layout and hooks
  coven wt --prune-merged              remove clean worktrees merged into the primary branch")]
    Wt {
        #[arg(
            help = "Branch to create or enter in the sibling <repo>.wt directory",
            conflicts_with_all = ["list", "doctor", "prune_merged", "prune_stale"],
            required_unless_present_any = ["list", "doctor", "prune_merged", "prune_stale"]
        )]
        branch: Option<String>,
        #[arg(long, conflicts_with_all = ["doctor", "prune_merged", "prune_stale"], help = "List worktrees with claim and dirty state")]
        list: bool,
        #[arg(
            long,
            help = "Print the listing or doctor report as JSON (machine-readable; requires --list or --doctor)"
        )]
        json: bool,
        #[arg(long, conflicts_with_all = ["list", "prune_merged", "prune_stale"], help = "Report protocol layout and hook issues (exits 1 when issues are found)")]
        doctor: bool,
        #[arg(long, conflicts_with_all = ["list", "doctor", "prune_stale"], help = "Remove clean worktrees whose branches are merged into the primary branch")]
        prune_merged: bool,
        #[arg(long, value_name = "DAYS", conflicts_with_all = ["list", "doctor", "prune_merged"], help = "Remove clean worktrees not modified for DAYS")]
        prune_stale: Option<u64>,
    },
    #[command(about = "Manage TTL-bounded agent branch claims")]
    Claim {
        #[command(subcommand)]
        command: ClaimCommand,
    },
    #[command(about = "Acquire and inspect repository maintenance exclusion")]
    Maintenance {
        #[command(subcommand)]
        command: MaintenanceCommand,
    },
    #[command(about = "Install Coven Parallel Work Protocol git hooks")]
    Hooks {
        #[command(subcommand)]
        command: HooksCommand,
    },
    #[command(about = "Replay/follow a session and forward input to live daemon sessions")]
    Attach {
        #[arg(help = "Session id, or a unique prefix of one (list ids with `coven sessions`)")]
        session_id: String,
    },
    #[command(about = "Summon an archived session back, then replay/follow it")]
    Summon {
        #[arg(
            help = "Session id, or a unique prefix of one (list ids with `coven sessions --all`)"
        )]
        session_id: String,
    },
    #[command(about = "Archive a completed session without deleting its events")]
    Archive {
        #[arg(help = "Session id, or a unique prefix of one (list ids with `coven sessions`)")]
        session_id: String,
    },
    #[command(
        about = "Permanently delete an eligible non-running session and its events; adopted or reserved sessions are retained"
    )]
    Sacrifice {
        #[arg(
            help = "Session id, or a unique prefix of one (list ids with `coven sessions --all`)"
        )]
        session_id: String,
        #[arg(long, help = "Confirm permanent deletion of an eligible session")]
        yes: bool,
    },
    #[command(about = "Kill a running session's process (its event log is kept)")]
    Kill {
        #[arg(help = "Session id, or a unique prefix of one (list ids with `coven sessions`)")]
        session_id: String,
    },
    #[command(about = "Guided repair flow for a registered repo")]
    #[command(after_help = "Examples:
  coven patch openclaw                                     guided repair for the registered repo
  coven patch openclaw \"fix failing gateway auth test\"     describe the issue up front
  coven patch openclaw \"fix auth\" --harness codex          pick the harness explicitly
  coven patch openclaw \"fix auth\" --dry-run                print the plan without launching
  coven patch openclaw \"fix auth\" --verify targeted-test   choose the verification profile")]
    Patch {
        #[arg(help = "Registered repo name (default: from ~/.coven/repos.toml, else `openclaw`)")]
        name: Option<String>,
        #[arg(num_args = 0.., help = "Issue text describing what is broken")]
        issue: Vec<String>,
        #[arg(long, help = "Override the repo path for this run")]
        repo: Option<PathBuf>,
        #[arg(
            long,
            help = "Harness to use: codex, claude, or copilot, or any adapter recipe you installed (`coven adapter list`). Defaults to the first available of codex, claude, copilot."
        )]
        harness: Option<String>,
        #[arg(
            long,
            value_name = "PROFILE",
            value_parser = ["auto", "pnpm-check", "targeted-test", "diff-only"],
            help = "Verification profile to run after the harness finishes"
        )]
        verify: Option<String>,
        #[arg(
            long,
            help = "Never prompt; requires issue text and --harness, and fails instead of asking"
        )]
        non_interactive: bool,
        #[arg(
            long,
            help = "Print the plan and repair brief without launching the harness"
        )]
        dry_run: bool,
        // Accepted for compatibility; patch sessions are always kept today.
        #[arg(long, hide = true)]
        keep_session: bool,
    },
    #[command(about = "Diagnose and relieve macOS system pressure")]
    Pc {
        #[command(subcommand)]
        command: Option<pc::PcCommand>,
    },
    #[command(
        about = "Show what's happening across your coven: daemon, sessions, familiars, skills, research, hub",
        alias = "overview"
    )]
    Status {
        #[arg(long, help = "Print status as JSON (machine-readable)")]
        json: bool,
    },
    #[command(
        about = "List the familiar roster from ~/.coven/familiars.toml, or create a familiar",
        alias = "familiar",
        args_conflicts_with_subcommands = true
    )]
    #[command(after_help = "Examples:
  coven familiars                 list the roster
  coven familiars sage            show sage's declared Ward surface
  coven familiar create Astra     add Astra to the roster and create its workspace")]
    Familiars {
        #[command(subcommand)]
        command: Option<familiar_create::FamiliarsCommand>,
        #[arg(help = "Familiar id: show its declared Ward surface (tiers) instead of the roster")]
        id: Option<String>,
        #[arg(long, help = "Print familiars as JSON (machine-readable)")]
        json: bool,
    },
    #[command(
        name = "eval-loop",
        about = "Drive the held-out eval loop for a familiar workspace (deterministic steps only; the harness proposes and judges)"
    )]
    #[command(after_help = "Examples:
  coven eval-loop init --workspace . --track prompt
  coven eval-loop noise start --workspace . --track prompt --runs 3
  coven eval-loop noise finalize --workspace . --track prompt
  coven eval-loop begin --familiar sage --track prompt
  coven eval-loop cases --familiar sage --track prompt --split train
  coven eval-loop decide --familiar sage --track prompt
  coven eval-loop ack --familiar sage --track prompt
Exit codes: 0 ok · 3 refused (JSON {refused, detail}) · 1 error")]
    EvalLoop {
        #[command(subcommand)]
        command: EvalLoopCommand,
    },
    #[command(about = "List installed skills from ~/.coven/skills/", alias = "skill")]
    Skills {
        #[arg(long, help = "Print skills as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "List familiar memory or open its private local dashboard")]
    Memory {
        #[command(subcommand)]
        command: Option<MemoryCommand>,
        #[arg(long, help = "Print memory files as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Manage enrolled devices and their grants")]
    Device {
        #[command(subcommand)]
        command: DeviceCommand,
    },
    #[command(about = "Show the research loop log from ~/.coven/research/")]
    Research {
        #[arg(long, help = "Print research rows as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Show the Coven Calls delegation ledger", alias = "call")]
    Calls {
        #[arg(help = "Call id for a detail view (omit to list all calls)")]
        id: Option<String>,
        #[arg(
            long,
            value_name = "ID",
            conflicts_with = "id",
            help = "List only the call whose callee session is this id"
        )]
        session: Option<String>,
        #[arg(
            long,
            value_name = "ID",
            conflicts_with = "id",
            help = "List only calls this familiar made or received"
        )]
        familiar: Option<String>,
        #[arg(long, help = "Print calls as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Inspect hub status, nodes, jobs, and routing (read-only)")]
    #[command(
        long_about = "Inspect hub status, nodes, jobs, and routing (read-only). These are read-only views over the multi-host hub control plane: hub role and queue depth, registered executor nodes, job and dispatch records, and the job-to-node routing table."
    )]
    Hub {
        #[command(subcommand)]
        command: HubCommand,
    },
    #[command(about = "Inspect multi-host scheduler decisions and loop recovery (read-only)")]
    Scheduler {
        #[command(subcommand)]
        command: SchedulerCommand,
    },
    #[command(
        hide = true,
        about = "Expose machine-facing Coven Automations protocol surfaces"
    )]
    Automations {
        #[command(subcommand)]
        command: AutomationsCommand,
    },
    #[command(
        hide = true,
        about = "Submit, read, watch and cancel one familiar mission on the running daemon"
    )]
    Missions {
        /// Require the daemon to verify the reviewed store for this operation.
        #[arg(long, global = true)]
        expected_principal: Option<String>,
        #[command(subcommand)]
        command: missions_cli::MissionsCommand,
    },
    #[command(
        hide = true,
        about = "Recover project roots held by dispatched sessions the daemon lost"
    )]
    Dispatch {
        #[command(subcommand)]
        command: DispatchCommand,
    },
    #[command(about = "Inspect travel-mode handoff state (read-only)")]
    Travel {
        #[command(subcommand)]
        command: TravelCommand,
    },
    #[command(
        about = "Manage model provider credentials (Anthropic, Codex) — runs in the Coven engine"
    )]
    Auth {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<OsString>,
    },
    #[command(about = "List available models — runs in the Coven engine")]
    Models {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<OsString>,
    },
    #[command(
        about = "Start the Agent Client Protocol server (stdio JSON-RPC) — runs in the Coven engine"
    )]
    Acp {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<OsString>,
    },
    #[command(about = "Run any Coven engine subcommand directly")]
    #[command(
        long_about = "Run Coven Code. Use `coven code update` to download, verify and select the latest stable engine. `coven code upgrade` is an alias. Other arguments are passed to the engine unchanged."
    )]
    Code {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<OsString>,
    },
}

#[derive(Subcommand, Debug)]
enum ConfigCommand {
    #[command(about = "Print the versioned resolved-path diagnostic")]
    Paths {
        #[arg(long, help = "Print the diagnostic as machine-readable JSON")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum MemoryCommand {
    #[command(about = "Open the private local memory dashboard")]
    Open,
    #[command(about = "Manage opt-in mobile memory access")]
    Mobile {
        #[command(subcommand)]
        command: MobileMemoryCommand,
    },
    #[command(about = "Preview or apply a familiar-scoped memory import")]
    Import {
        #[arg(long, value_name = "FAMILIAR", value_parser = parse_nonempty_arg)]
        familiar: String,
        #[arg(long, value_enum, default_value = "native")]
        source: MemoryImportSourceArg,
        #[arg(long, value_name = "PATH", required_if_eq("source", "openclaw"))]
        openclaw_root: Option<PathBuf>,
        #[arg(long, help = "Apply the import; otherwise only preview it")]
        apply: bool,
        #[arg(long, help = "Print the import report as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Restore files created by a familiar memory import")]
    Restore {
        #[arg(long, value_name = "FAMILIAR", value_parser = parse_nonempty_arg)]
        familiar: String,
        #[arg(long, value_name = "BUNDLE", value_parser = parse_nonempty_arg)]
        bundle: String,
        #[arg(long, help = "Print the restore report as JSON (machine-readable)")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum MobileMemoryCommand {
    #[command(about = "Export private current authority for mobile restoration")]
    Restore {
        #[command(subcommand)]
        command: MobileRestoreCommand,
    },
    #[command(about = "Configure outbound relay access for already-paired devices")]
    Relay {
        #[command(subcommand)]
        command: MobileRelayCommand,
    },
    #[command(about = "Enable the private-network TLS mobile gateway")]
    Enable {
        #[arg(long, value_name = "PRIVATE_ADDRESS:PORT")]
        bind: std::net::SocketAddr,
        #[arg(long, value_name = "HTTPS_URL")]
        endpoint: String,
    },
    #[command(about = "Disable the mobile gateway while retaining pairing state")]
    Disable {
        #[arg(long, requires = "confirm_forget_devices")]
        forget_devices: bool,
        #[arg(long, requires = "forget_devices")]
        confirm_forget_devices: bool,
    },
    #[command(about = "Show mobile gateway status")]
    Status {
        #[arg(long, help = "Print status as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Start a short-lived mobile pairing session")]
    Pair,
    #[command(about = "List or revoke paired mobile devices")]
    Devices {
        #[command(subcommand)]
        command: Option<MobileDeviceCommand>,
        #[arg(long, help = "Print devices as JSON (machine-readable)")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum MobileRestoreCommand {
    #[command(about = "Restore a selected mobile snapshot with complete latest signed authority")]
    Install {
        #[arg(long, value_name = "PRIVATE_FILE")]
        authority: PathBuf,
        #[arg(
            long,
            value_name = "PRIVATE_HOME",
            help = "Separate selected snapshot home; copied only after the restore fence is durable"
        )]
        snapshot_home: PathBuf,
        #[arg(
            long,
            allow_hyphen_values = true,
            help = "Previously pinned installation fingerprint (base64url)"
        )]
        installation_fingerprint: String,
        #[arg(long, help = "Stable UUID for this restore and every retry")]
        operation_id: uuid::Uuid,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Export current authority and routing generation evidence")]
    Export {
        #[arg(
            long,
            value_name = "PRIVATE_FILE",
            help = "New file in a private directory outside mobile state; never overwritten"
        )]
        output: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum MobileRelayCommand {
    #[command(about = "Add or update one WSS relay endpoint, preserving current enablement")]
    Add {
        #[arg(long, value_name = "WSS_URL")]
        endpoint: String,
        #[arg(
            long,
            value_name = "PEM_FILE",
            help = "Explicit certificate authorities for this endpoint (replaces public roots)"
        )]
        ca_certificate: Vec<PathBuf>,
    },
    #[command(about = "Remove a configured relay endpoint")]
    Remove {
        #[arg(long, value_name = "WSS_URL")]
        endpoint: String,
    },
    #[command(about = "Enable configured relays using the existing host identity")]
    Enable,
    #[command(about = "Disable relay access while retaining paired devices and endpoint settings")]
    Disable,
    #[command(
        about = "Reset relay settings to disabled with no endpoints, retaining devices and identity"
    )]
    Reset {
        #[arg(
            long,
            help = "Confirm discarding all relay endpoints and certificate trust"
        )]
        yes: bool,
    },
    #[command(about = "Show relay configuration status (not connection status)")]
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum MobileDeviceCommand {
    #[command(about = "Revoke a paired device")]
    Revoke {
        #[arg(value_name = "DEVICE_ID")]
        device_id: Uuid,
    },
}

#[derive(Subcommand, Debug)]
enum DeviceCommand {
    #[command(about = "List enrolled devices")]
    List {
        #[arg(long, help = "Print devices as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Inspect one enrolled device and its grant")]
    Inspect {
        #[arg(value_name = "DEVICE", value_parser = parse_nonempty_arg)]
        device: String,
        #[arg(long, help = "Print device status as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Rename an enrolled device")]
    Rename {
        #[arg(value_name = "DEVICE", value_parser = parse_nonempty_arg)]
        device: String,
        #[arg(value_name = "NAME", value_parser = parse_nonempty_arg)]
        name: String,
    },
    #[command(
        about = "Temporarily disable a device without ending its enrolment",
        long_about = "Temporarily disable a device without ending its enrolment.\n\n\
                      Unlike `revoke`, this is reversible: the device's grant and \
                      authorization key are left intact, so `device resume` restores \
                      access without pairing again. Resuming grants nothing new -- the \
                      grant is still checked against its own scopes, assurance floor and \
                      expiry on every request, so a grant that expired or was tightened \
                      during the suspension stays unusable."
    )]
    Suspend {
        #[arg(value_name = "DEVICE", value_parser = parse_nonempty_arg)]
        device: String,
    },
    #[command(about = "Lift a suspension and restore the device's existing grant")]
    Resume {
        #[arg(value_name = "DEVICE", value_parser = parse_nonempty_arg)]
        device: String,
    },
    #[command(about = "Revoke an enrolled device")]
    Revoke {
        #[arg(value_name = "DEVICE", value_parser = parse_nonempty_arg)]
        device: String,
        #[arg(long, value_enum, default_value = "ordinary")]
        reason: DeviceRevocationReasonArg,
    },
    #[command(about = "Reissue an enrolled device grant")]
    Grant {
        #[command(subcommand)]
        command: DeviceGrantCommand,
    },
    #[command(
        about = "Replace a device with an already-paired device and transfer its grant policy"
    )]
    Rotate {
        #[arg(value_name = "OLD_DEVICE", value_parser = parse_nonempty_arg)]
        old_device: String,
        #[arg(value_name = "REPLACEMENT_DEVICE", value_parser = parse_nonempty_arg)]
        replacement_device: String,
    },
    #[command(
        about = "Introduce a new installation through an already trusted device",
        long_about = "Introduce a new installation through an already trusted device.\n\n\
                      Reads the new installation's signed introduction envelope, prints every \
                      signed field, and, after you type `introduce`, admits it over the local \
                      owner socket. The named introducer must then approve on its own device \
                      with a fresh step-up. Requires an installed introduction policy and a \
                      running daemon with the mobile gateway enabled."
    )]
    Introduce {
        #[arg(long, value_name = "ENVELOPE_JSON")]
        request: PathBuf,
        #[arg(long, help = "Skip the typed confirmation after the review is printed")]
        yes: bool,
    },
    #[command(
        about = "Recover access with the owner-root key when no trusted device remains",
        long_about = "Recover access with the owner-root key when no trusted device remains.\n\n\
                      Reads the recovering device's signed envelope, prints every signed field \
                      and what recovery will not do, and signs only after you type `recover`. \
                      Recovery enrolls one device within the installed policy. It never rotates \
                      the owner root, revokes other devices or changes familiar identity."
    )]
    Recover {
        #[arg(long, value_name = "ENVELOPE_JSON")]
        request: PathBuf,
        #[arg(
            long,
            value_name = "PEM",
            help = "Owner-root private key file (outside COVEN_HOME)"
        )]
        root_key: PathBuf,
        #[arg(long, help = "Skip the typed confirmation after the review is printed")]
        yes: bool,
    },
    #[command(about = "Configure optional device attestation trust (owner-supplied anchors)")]
    Attestation {
        #[command(subcommand)]
        command: AttestationCommand,
    },
    #[command(about = "Register or list optional passkey recovery factors")]
    Passkey {
        #[command(subcommand)]
        command: PasskeyCommand,
    },
    #[command(about = "Manage the offline owner-root credential")]
    OwnerRoot {
        #[command(subcommand)]
        command: OwnerRootCommand,
    },
    #[command(about = "Show or change the protected trusted-device introduction policy")]
    IntroductionPolicy {
        #[command(subcommand)]
        command: IntroductionPolicyCommand,
    },
}

#[derive(Subcommand, Debug)]
enum AttestationCommand {
    #[command(about = "Show configured attestation anchors and official apps")]
    Show {
        #[arg(long, help = "Print the configuration as JSON (machine-readable)")]
        json: bool,
    },
    #[command(
        about = "Trust an Android attestation root certificate you supply (PEM or DER)",
        long_about = "Trust an Android attestation root certificate you supply (PEM or DER).\n\n\
                      Coven compiles in no vendor roots. An anchor can only raise a device's \
                      assurance attribute to verified_hardware_key or verified_official_app; it \
                      never creates identity or authority, and devices without attestation keep \
                      working under owner policy."
    )]
    AddAndroidRoot {
        #[arg(long, value_name = "CERTIFICATE")]
        certificate: PathBuf,
    },
    #[command(about = "Name an official Android app (package and signing-certificate SHA-256)")]
    AddOfficialAndroidApp {
        #[arg(long, value_name = "PACKAGE")]
        package: String,
        #[arg(long, value_name = "BASE64URL_SHA256")]
        signature_digest: String,
    },
    #[command(
        about = "Trust an Apple App Attest anchor certificate you supply (PEM or DER)",
        long_about = "Trust an Apple App Attest anchor certificate you supply (PEM or DER).\n\n\
                      Coven compiles in no vendor roots and never contacts Apple. An anchor can \
                      only raise a device's assurance attribute to verified_official_app for an \
                      app you also name; it never creates identity or authority, and devices \
                      without attestation keep working under owner policy."
    )]
    AddAppleRoot {
        #[arg(long, value_name = "CERTIFICATE")]
        certificate: PathBuf,
    },
    #[command(about = "Name an official Apple app (team ID and bundle ID)")]
    AddOfficialAppleApp {
        #[arg(long, value_name = "TEAM_ID")]
        team_id: String,
        #[arg(long, value_name = "BUNDLE_ID")]
        bundle_id: String,
    },
    #[command(about = "Remove every anchor and official app")]
    Clear,
}

#[derive(Subcommand, Debug)]
enum PasskeyCommand {
    #[command(
        about = "Register a passkey as a recovery factor (owner-root signed)",
        long_about = "Register a passkey as a recovery factor, signed by the owner root.\n\n\
                      Reads the registration and the passkey's possession assertion that the \
                      client produced, prints every signed field, and signs only after you type \
                      `register`. A passkey is never a device: it can fill at most one approval \
                      of a threshold introduction that still needs a trusted device."
    )]
    Register {
        #[arg(long, value_name = "REGISTRATION_JSON")]
        registration: PathBuf,
        #[arg(long, value_name = "ASSERTION_JSON")]
        assertion: PathBuf,
        #[arg(
            long,
            value_name = "PEM",
            help = "Owner-root private key file (outside COVEN_HOME)"
        )]
        root_key: PathBuf,
        #[arg(long, help = "Skip the typed confirmation after the review is printed")]
        yes: bool,
    },
    #[command(about = "List registered passkeys and whether each is synced")]
    List {
        #[arg(long, help = "Print passkeys as JSON (machine-readable)")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum OwnerRootCommand {
    #[command(
        about = "Generate an owner-root key outside COVEN_HOME",
        long_about = "Generate an owner-root P-256 key and write it to a new file outside \
                      COVEN_HOME. Coven stores only the public key, at policy install. Keep \
                      the file offline: it is required to approve any introduction-policy \
                      downgrade."
    )]
    Generate {
        #[arg(long, value_name = "PATH")]
        out: PathBuf,
    },
    #[command(
        about = "Rotate the owner-root key (owner identity rotation)",
        long_about = "Rotate the owner-root key: an explicit, audited owner identity rotation.\n\n\
                      Both the installed key and the new key sign one exact action after you \
                      review it and type `rotate`. Policy, devices, grants and familiars are \
                      unchanged. A lost root key cannot be rotated; that requires a trust-domain \
                      reset."
    )]
    Rotate {
        #[arg(
            long,
            value_name = "PEM",
            help = "Installed owner-root key (outside COVEN_HOME)"
        )]
        root_key: PathBuf,
        #[arg(
            long,
            value_name = "PEM",
            help = "New owner-root key from `owner-root generate`"
        )]
        new_root_key: PathBuf,
        #[arg(long, help = "Skip the typed confirmation after the review is printed")]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
enum IntroductionPolicyCommand {
    #[command(about = "Show the installed introduction policy")]
    Show {
        #[arg(long, help = "Print the policy as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Install the first policy, registering the owner-root key")]
    Install(IntroductionPolicyArgs),
    #[command(about = "Replace the policy with an owner-root signature (may downgrade)")]
    Replace(IntroductionPolicyArgs),
}

#[derive(clap::Args, Debug)]
struct IntroductionPolicyArgs {
    #[arg(
        long,
        value_name = "PEM",
        help = "Owner-root private key file (outside COVEN_HOME)"
    )]
    root_key: PathBuf,
    #[arg(
        long = "introducer",
        value_name = "DEVICE_ID",
        required = true,
        help = "Device allowed to introduce new devices; repeat for several"
    )]
    introducers: Vec<Uuid>,
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u16).range(1..=16),
        help = "Approvals a new device needs from distinct introducers (1 to the number of \
                introducers; there is no default)"
    )]
    required_approvals: u16,
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        required = true,
        help = "Scopes an introduced grant may carry; repeat or comma-separate values"
    )]
    scope: Vec<DeviceScopeArg>,
    #[arg(
        long,
        value_name = "DAYS",
        value_parser = clap::value_parser!(u16).range(1..=365),
        help = "Maximum lifetime of an introduced grant in whole days (1-365)"
    )]
    max_grant_days: u16,
    #[arg(long, value_enum, help = "Fresh assurance the introducer must prove")]
    assurance: IntroductionAssuranceArg,
    #[arg(
        long,
        value_name = "SECONDS",
        value_parser = clap::value_parser!(u32).range(1..=120),
        help = "Maximum age of the introducer's step-up (1-120 seconds)"
    )]
    max_step_up_seconds: u32,
    #[arg(
        long,
        value_enum,
        default_value = "unattested-device",
        help = "Attestation floor for introduced devices; the default keeps self-built and \
                unattested clients working"
    )]
    minimum_attestation: IntroductionAttestationArg,
    #[arg(long, help = "Skip the typed confirmation after the review is printed")]
    yes: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum IntroductionAttestationArg {
    UnattestedDevice,
    VerifiedHardwareKey,
    VerifiedOfficialApp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum IntroductionAssuranceArg {
    FreshUserVerification,
    FreshBiometric,
}

impl IntroductionPolicyArgs {
    fn into_change(self, kind: mobile_memory::policy_cli::PolicyChangeKind) -> Result<()> {
        let mut introducers = self.introducers;
        introducers.sort_unstable();
        if introducers.windows(2).any(|window| window[0] == window[1]) {
            bail!("introducers must be unique");
        }
        let policy = mobile_memory::introduction::IntroductionPolicy {
            eligible_introducers: introducers,
            required_approvals: self.required_approvals,
            allowed_scopes: canonical_device_scopes(self.scope)?,
            maximum_grant_lifetime_seconds: u32::from(self.max_grant_days) * 86_400,
            required_assurance: match self.assurance {
                IntroductionAssuranceArg::FreshUserVerification => {
                    mobile_memory::assurance::RequestedAssurance::FreshUserVerification
                }
                IntroductionAssuranceArg::FreshBiometric => {
                    mobile_memory::assurance::RequestedAssurance::FreshBiometric
                }
            },
            maximum_step_up_age_seconds: self.max_step_up_seconds,
            minimum_attestation: match self.minimum_attestation {
                IntroductionAttestationArg::UnattestedDevice => {
                    mobile_memory::attestation::DeviceAttestation::UnattestedDevice
                }
                IntroductionAttestationArg::VerifiedHardwareKey => {
                    mobile_memory::attestation::DeviceAttestation::VerifiedHardwareKey
                }
                IntroductionAttestationArg::VerifiedOfficialApp => {
                    mobile_memory::attestation::DeviceAttestation::VerifiedOfficialApp
                }
            },
        };
        mobile_memory::policy_cli::run_root_change(kind, &self.root_key, policy, self.yes)
    }
}

#[derive(Subcommand, Debug)]
enum DeviceGrantCommand {
    #[command(about = "Reissue a grant with an exact replacement policy")]
    Reissue {
        #[arg(value_name = "DEVICE", value_parser = parse_nonempty_arg)]
        device: String,
        #[arg(
            long,
            value_enum,
            value_delimiter = ',',
            required = true,
            help = "Replacement scope set; repeat or comma-separate values"
        )]
        scope: Vec<DeviceScopeArg>,
        #[arg(long, value_enum, default_value = "possession")]
        minimum_assurance: DeviceAssuranceArg,
        #[arg(
            long,
            value_enum,
            value_delimiter = ',',
            help = "Scopes that require fresh user verification"
        )]
        require_fresh_user_verification_for: Vec<DeviceScopeArg>,
        #[arg(
            long,
            value_name = "DAYS",
            required = true,
            value_parser = clap::value_parser!(u16).range(1..=365),
            help = "Grant lifetime in whole days (1-365)"
        )]
        expires_in_days: u16,
        #[arg(long, help = "Restrict the grant to direct authenticated transport")]
        direct_only: bool,
    },
}

#[derive(Subcommand, Debug)]
enum SessionsCommand {
    #[command(about = "Full-text search session event payloads")]
    Search {
        #[arg(help = "Full-text query (FTS5 syntax, e.g. `phoenix OR rises`)")]
        query: String,
        #[arg(long, help = "Print search hits as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Show one session's record (metadata, status, ritual state)")]
    Show {
        #[arg(help = "Session id, or a unique prefix of one (list ids with `coven sessions`)")]
        session_id: String,
        #[arg(long, help = "Print the session record as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "List a session's recorded events (redacted payloads)")]
    Events {
        #[arg(help = "Session id, or a unique prefix of one (list ids with `coven sessions`)")]
        session_id: String,
        #[arg(
            long,
            value_name = "SEQ",
            help = "Only return events after this sequence cursor"
        )]
        after_seq: Option<u64>,
        #[arg(long, value_name = "N", help = "Return at most N events")]
        limit: Option<u64>,
        #[arg(long, help = "Print the event envelope as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Print a session's log lines without attaching")]
    Log {
        #[arg(help = "Session id, or a unique prefix of one (list ids with `coven sessions`)")]
        session_id: String,
        #[arg(long, help = "Print log lines as JSON (machine-readable)")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum HubCommand {
    #[command(about = "Show hub role, node availability, and queue depth")]
    Status {
        #[arg(long, help = "Print hub status as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "List registered executor nodes, or show one node")]
    Nodes {
        #[arg(help = "Node id for a detail view (omit to list all nodes)")]
        id: Option<String>,
        #[arg(long, help = "Print nodes as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "List hub jobs, or show one job")]
    Jobs {
        #[arg(help = "Job id for a detail view (omit to list jobs)")]
        id: Option<String>,
        #[arg(
            long,
            value_name = "STATE",
            value_parser = ["queued", "assigned", "held", "completed", "failed", "cancelled"],
            conflicts_with = "id",
            help = "Only show jobs in this state (list mode only)"
        )]
        state: Option<String>,
        #[arg(long, help = "Print jobs as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Show the executor dispatch record for a job")]
    Dispatch {
        #[arg(help = "Job id whose dispatch record to show (list ids with `coven hub jobs`)")]
        job_id: String,
        #[arg(long, help = "Print the dispatch record as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Show the job→node routing table")]
    Routing {
        #[arg(long, help = "Print routes as JSON (machine-readable)")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum SchedulerCommand {
    #[command(about = "Show one scheduler decision (target, reason, inputs)")]
    Decision {
        #[arg(help = "Decision id (find ids in `coven hub routing` DECISION column)")]
        id: String,
        #[arg(long, help = "Print the decision record as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Show a scheduler loop's recovery state and preserved subqueue")]
    Loop {
        #[arg(help = "Loop id (returned by scheduler redispatch responses)")]
        loop_id: String,
        #[arg(long, help = "Print the loop state as JSON (machine-readable)")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum AutomationsCommand {
    #[command(
        about = "Inspect Automations facts and explicit evidence gaps through the owner-local daemon"
    )]
    Doctor {
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Inspect scheduler leadership, last pass, and queue through the local daemon"
    )]
    Status {
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Inspect one occurrence and its bounded run history")]
    Occurrence {
        id: String,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Inspect one run without raw logs or private failure text")]
    Run {
        id: String,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Inspect one run's attempts, fences, and retry classifications")]
    Attempts {
        run_id: String,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Explain what decides whether one routine runs next")]
    Explain {
        automation_id: String,
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Preview the slots the planner would consider in a window (read-only, --dry-run)"
    )]
    Schedule {
        /// Window start, RFC 3339; slots at or after it are listed
        #[arg(long, value_parser = parse_rfc3339_arg)]
        from: String,
        /// Window end, RFC 3339; slots before it are listed (at most 15 days after --from)
        #[arg(long, value_parser = parse_rfc3339_arg)]
        to: String,
        /// Preview one routine instead of every routine
        #[arg(long)]
        automation: Option<String>,
        /// When the next planning pass is assumed to run, RFC 3339 (default: now)
        #[arg(long, value_parser = parse_rfc3339_arg)]
        observed_at: Option<String>,
        /// The most rows to return
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=500))]
        limit: Option<u16>,
        /// Required: the command only previews; no form changes the schedule
        #[arg(long, required = true)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Preview which recovery the stored evidence supports for one held run (--dry-run)"
    )]
    Reconcile {
        run_id: String,
        /// Required: only the read-only preview exists
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Cancel a running automation through the owner-local daemon")]
    Cancel {
        #[arg(value_parser = automations::cancel_cli::parse_run)]
        run_id: automations::contract::types::RunId,
        /// Confirm the required state for a new cancellation
        #[arg(long, value_parser = ["running"])]
        expected_state: String,
        /// Record a reason of at most 500 characters
        #[arg(long, value_parser = automations::cancel_cli::parse_reason)]
        reason: Option<automations::contract::types::CommandReason>,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Retry a run held after a failure, before its deadline")]
    Retry {
        run_id: String,
        /// The run's latest attempt, which the retry follows
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        prior_attempt: u16,
        /// How that attempt settled
        #[arg(long, value_enum)]
        prior_disposition: automations::retry_cli::PriorDisposition,
        /// A note recorded with the new attempt
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Page through committed events through the owner-local daemon")]
    Events {
        /// The stream to read; the feed is every stream's events in commit order
        #[arg(long, value_enum, default_value = "feed")]
        stream: automations::events_cli::StreamArg,
        /// The routine, occurrence or run whose stream to read; not used with the feed
        #[arg(long)]
        id: Option<String>,
        /// Return the events after this cursor, taken from an earlier page
        #[arg(
            long,
            conflicts_with = "from",
            value_parser = clap::value_parser!(u64).range(..=automations::events_cli::CURSOR_MAX)
        )]
        after: Option<u64>,
        /// Start at the first event recorded at or after this RFC 3339 time
        #[arg(long)]
        from: Option<String>,
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=1000))]
        limit: u16,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Inspect occurrence lease metadata through the owner-local daemon")]
    Leases {
        #[arg(long)]
        automation_id: Option<String>,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u8).range(1..=100))]
        limit: u8,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Expose the native conformance target protocol")]
    Conformance {
        #[command(subcommand)]
        command: AutomationsConformanceCommand,
    },
    /// The scoped read service's MCP relay. A Runtime Authority harness
    /// launches it from the daemon's MCP configuration; it is not run by hand.
    #[command(hide = true, name = "scoped-read-relay")]
    ScopedReadRelay,
    /// The owner's Anthropic API key for Runtime Authority runs. Hidden until
    /// those runs ship.
    #[command(hide = true, name = "api-key")]
    ApiKey {
        #[command(subcommand)]
        command: ApiKeyCommand,
    },
}

#[derive(Subcommand, Debug)]
enum ApiKeyCommand {
    /// Save the key read from standard input, replacing any saved key.
    Set,
    /// Say whether a key is saved, without showing it.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Remove the saved key.
    Remove,
}

#[derive(Subcommand, Debug)]
enum AutomationsConformanceCommand {
    #[command(hide = true, name = "command-crash-worker")]
    CommandCrashWorker,
    #[command(hide = true, name = "result-delivery-crash-worker")]
    ResultDeliveryCrashWorker,
    #[command(hide = true, name = "run-settlement-crash-worker")]
    RunSettlementCrashWorker,
    #[command(hide = true, name = "run-launch-crash-worker")]
    RunLaunchCrashWorker,
    #[command(hide = true, name = "attempt-retry-crash-worker")]
    AttemptRetryCrashWorker,
    #[command(hide = true, name = "occurrence-recovery-crash-worker")]
    OccurrenceRecoveryCrashWorker,
    #[command(hide = true, name = "run-cancellation-crash-worker")]
    RunCancellationCrashWorker,
    #[command(hide = true, name = "flat-cancellation-crash-worker")]
    FlatCancellationCrashWorker,
    #[command(hide = true, name = "timeout-enforcement-crash-worker")]
    TimeoutEnforcementCrashWorker,
    #[command(hide = true, name = "held-settlement-crash-worker")]
    HeldSettlementCrashWorker,
    #[command(hide = true, name = "automatic-retry-crash-worker")]
    AutomaticRetryCrashWorker,
    #[command(hide = true, name = "retry-timeout-crash-worker")]
    RetryTimeoutCrashWorker,
    #[command(hide = true, name = "waiting-retry-cancellation-crash-worker")]
    WaitingRetryCancellationCrashWorker,
    #[command(hide = true, name = "run-now-crash-worker")]
    RunNowCrashWorker,
    #[command(hide = true, name = "run-now-envelope-crash-worker")]
    RunNowEnvelopeCrashWorker,
    #[command(hide = true, name = "tick-crash-worker")]
    TickCrashWorker,
    #[command(hide = true, name = "no-process-receipt-crash-worker")]
    NoProcessReceiptCrashWorker,
    #[command(hide = true, name = "event-feed-crash-worker")]
    EventFeedCrashWorker,
    #[command(hide = true, name = "cancellation-timeout-crash-worker")]
    CancellationTimeoutCrashWorker,
    #[command(hide = true, name = "scoped-read-crash-worker")]
    ScopedReadCrashWorker,
    #[command(about = "Print the native conformance suites supported by this binary")]
    Capability,
    #[command(about = "Evaluate one conformance suite request from standard input")]
    Evaluate,
    #[command(hide = true, name = "scheduler-leadership-probe")]
    SchedulerLeadershipProbe {
        #[arg(long, hide = true)]
        home: PathBuf,
        #[arg(long, hide = true)]
        at: String,
    },
}

#[derive(Subcommand, Debug)]
enum TravelCommand {
    #[command(about = "Show a travel client's handoff state machine view")]
    State {
        #[arg(long, value_name = "CLIENT_ID", help = "Travel client id to inspect")]
        client: String,
        #[arg(
            long,
            value_name = "PROFILE_ID",
            help = "Travel profile id to check freshness against"
        )]
        profile: Option<String>,
        #[arg(long, help = "Print the travel state as JSON (machine-readable)")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum AdapterCommand {
    #[command(about = "List configured harness adapters")]
    List {
        #[arg(long, help = "Print adapter reports as JSON")]
        json: bool,
    },
    #[command(
        about = "Diagnose all adapters, or one adapter id (exits 1 if any listed adapter is unavailable)"
    )]
    Doctor {
        #[arg(help = "Adapter id to diagnose")]
        adapter: Option<String>,
        #[arg(long, help = "Print checks as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Install a trusted local adapter recipe")]
    Install {
        #[arg(help = "Adapter recipe to install")]
        adapter: String,
    },
    #[command(
        about = "List the models an adapter's CLI reports for the signed-in account (asks the CLI each time)"
    )]
    Models {
        #[arg(help = "Adapter id to ask")]
        adapter: String,
        #[arg(long, help = "Print the model list as JSON")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ExecutorCommand {
    #[command(about = "Print this node's executor availability envelope as JSON")]
    Probe,
    #[command(about = "Run one hub-dispatched job from a JSON spec on stdin")]
    RunJob,
}

#[derive(Subcommand, Debug)]
enum DaemonCommand {
    #[command(about = "Start the background daemon that hosts live sessions")]
    Start,
    #[command(about = "Restart the background daemon")]
    Restart,
    #[command(about = "Show whether the daemon is running")]
    Status {
        #[arg(long, help = "Print daemon status as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Stop the background daemon")]
    Stop,
    #[command(hide = true)]
    Serve {
        #[arg(long, hide = true)]
        managed_started_at: Option<String>,
        #[arg(
            long,
            value_name = "ADDR",
            help = "Also bind an HTTP TCP listener at ADDR (e.g. 127.0.0.1:3000). \
                    The API is unauthenticated — bind only to loopback for local \
                    dev (e.g. cockpit via Vite proxy). Do not expose to non-loopback \
                    interfaces or untrusted networks."
        )]
        tcp: Option<String>,
        #[arg(
            long = "allow-host",
            value_name = "HOST",
            help = "Also accept this Host header and matching HTTPS Origin on the \
                    --tcp listener, in addition to loopback (repeatable). For a \
                    trusted reverse proxy that forwards a fixed hostname it cannot \
                    rewrite — e.g. a Tailscale-served FQDN. Exact host match. The \
                    API is still unauthenticated, so only add a host fronted by an \
                    authenticated transport (Tailscale/SSH); the bind stays loopback."
        )]
        allow_host: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
enum EngineCommand {
    #[command(about = "Update the engine coven uses to the latest stable release")]
    Update(engine_update::UpdateArgs),
    #[command(about = "Show resolved engine path, source, version, and pin state")]
    Status {
        #[arg(long, help = "Emit JSON")]
        json: bool,
    },
    #[command(about = "Download and install the pinned engine into ~/.coven/engine")]
    Install {
        #[arg(long, help = "Install a specific version instead of the default")]
        version: Option<String>,
        #[arg(
            long = "sha256",
            value_name = "HEX",
            help = "Expected SHA-256 of the engine archive when no built-in pin exists"
        )]
        sha256: Option<String>,
        #[arg(long, help = "Reinstall even if already present")]
        force: bool,
    },
    #[command(about = "Print the engine binary path coven will use (exit 1 if none)")]
    Which,
}

#[derive(Subcommand, Debug)]
enum WardCommand {
    #[command(about = "List pending Ward proposals awaiting the principal")]
    Pending {
        #[arg(help = "Proposal id: show one staged proposal instead of the list")]
        id: Option<String>,
        #[arg(long, help = "Print proposals as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Approve and apply a pending Ward proposal")]
    Approve {
        #[arg(help = "Proposal id")]
        id: String,
        #[arg(
            long,
            value_name = "TEXT",
            help = "Principal rationale (required by some approval paths)"
        )]
        note: Option<String>,
        #[arg(long, help = "Print the API decision report as JSON")]
        json: bool,
    },
    #[command(about = "Reject a pending Ward proposal without applying it")]
    Reject {
        #[arg(help = "Proposal id")]
        id: String,
        #[arg(long, value_name = "TEXT", help = "Principal rejection rationale")]
        note: Option<String>,
        #[arg(long, help = "Print the API decision report as JSON")]
        json: bool,
    },
    #[command(about = "Show the append-only ward_audit ledger for one familiar")]
    Audit {
        #[arg(help = "Familiar id (familiars.toml key)")]
        familiar: String,
        #[arg(
            long,
            value_name = "N",
            help = "Maximum rows to show, newest first (default 100, max 1000)"
        )]
        limit: Option<u32>,
        #[arg(
            long,
            value_name = "TYPE",
            help = "Only rows with this ward_audit event type (for example proposal_submitted, proposal_window_opened, proposal_approved or apply_audit; any coven-threads-core event tag)"
        )]
        event: Option<String>,
        #[arg(long, help = "Print the ledger as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Inventory all opened audit windows without repair or authorization")]
    AuditCensus {
        #[arg(long, default_value_t = 10_000, value_parser = clap::value_parser!(u32).range(1..=100_000),
              help = "Fail rather than truncate above this many relevant audit rows")]
        max_audit_rows: u32,
        #[arg(long, help = "Print the complete audit-only census as JSON")]
        json: bool,
    },
    #[command(about = "Migrate Ward v0.1 ward.toml files to Phase-2 WardConfig")]
    Migrate {
        #[arg(long, value_name = "ID", help = "Only migrate the named familiar")]
        familiar: Option<String>,
        #[arg(
            long,
            value_name = "FPR",
            help = "Principal key fingerprint to write into migrated WardConfig"
        )]
        fingerprint: String,
        #[arg(long, help = "Write changes; default is a dry-run report")]
        apply: bool,
    },
}

#[derive(Subcommand, Debug)]
enum LogsCommand {
    #[command(about = "Prune expired raw artifacts and old redacted event logs")]
    Prune {
        #[arg(long, help = "Report what would be pruned without deleting rows")]
        dry_run: bool,
        #[arg(
            long,
            value_name = "DAYS",
            help = "Override raw artifact retention days"
        )]
        raw_days: Option<u64>,
        #[arg(
            long,
            value_name = "DAYS",
            help = "Override redacted event retention days"
        )]
        event_days: Option<u64>,
    },
}

#[derive(clap::Args, Debug, Clone)]
struct EvalLoopTarget {
    #[arg(
        long,
        value_name = "PATH",
        help = "Familiar workspace path (wins over --familiar)"
    )]
    workspace: Option<PathBuf>,
    #[arg(
        long,
        value_name = "ID",
        help = "Familiar id, resolved through ~/.coven/familiars.toml"
    )]
    familiar: Option<String>,
    #[arg(long, value_name = "TRACK", help = "synthesis | prompt | memory")]
    track: String,
}

#[derive(Subcommand, Debug)]
enum EvalLoopCommand {
    #[command(about = "Scaffold evals/<track>/{cases.jsonl,judge.md,config.json}")]
    Init {
        #[command(flatten)]
        target: EvalLoopTarget,
        #[arg(
            long,
            default_value_t = 30,
            help = "Percent of cases held out as the test split"
        )]
        test_pct: u8,
    },
    #[command(about = "Estimate the noise floor from repeated baseline scorings")]
    Noise {
        #[command(subcommand)]
        command: EvalLoopNoiseCommand,
    },
    #[command(
        about = "Start one iteration: validate, check headroom/noise/baseline, lock, write context.json"
    )]
    Begin {
        #[command(flatten)]
        target: EvalLoopTarget,
        #[arg(
            long,
            help = "Adopt the daemon-enqueued eval-loop/run.json instead of creating a new run"
        )]
        from_run_json: bool,
        #[arg(
            long,
            help = "Proceed even if the previous iteration's trace was not acknowledged"
        )]
        ack_unreviewed: bool,
    },
    #[command(about = "Emit the cases for a split (test is gated on proposal.json)")]
    Cases {
        #[command(flatten)]
        target: EvalLoopTarget,
        #[arg(long, value_name = "SPLIT", help = "train | test")]
        split: String,
    },
    #[command(
        about = "Apply the accept rule, leak check, write the results.tsv row, release the lock"
    )]
    Decide {
        #[command(flatten)]
        target: EvalLoopTarget,
    },
    #[command(about = "Acknowledge the last iteration's trace (human read receipt)")]
    Ack {
        #[command(flatten)]
        target: EvalLoopTarget,
    },
    #[command(about = "Show iteration history, noise, baseline and lock state for a track")]
    Status {
        #[command(flatten)]
        target: EvalLoopTarget,
        #[arg(
            long,
            default_value_t = 10,
            help = "Number of most recent iterations to include"
        )]
        last: usize,
    },
}

#[derive(Subcommand, Debug)]
enum EvalLoopNoiseCommand {
    #[command(about = "Write the noise plan and print the cases the harness must score")]
    Start {
        #[command(flatten)]
        target: EvalLoopTarget,
        #[arg(
            long,
            default_value_t = 3,
            help = "Number of repeated test-split scorings"
        )]
        runs: u32,
    },
    #[command(about = "Compute stddev/floor from the passes and write noise.json + baseline.json")]
    Finalize {
        #[command(flatten)]
        target: EvalLoopTarget,
    },
}

#[derive(Subcommand, Debug)]
enum ClaimCommand {
    #[command(about = "Claim a branch for the current agent")]
    Acquire {
        #[arg(help = "Branch to claim")]
        branch: String,
    },
    #[command(about = "Release this agent's claim for a branch")]
    Release {
        #[arg(help = "Branch to release")]
        branch: String,
    },
    #[command(about = "Extend this agent's claim TTL for a branch")]
    Heartbeat {
        #[arg(help = "Branch whose claim should be extended")]
        branch: String,
    },
    #[command(about = "Record the current HEAD for later hook canary checks")]
    Canary {
        #[arg(help = "Branch to associate with the current HEAD snapshot")]
        branch: String,
    },
    #[command(about = "Show active and expired claims for this repository")]
    Status {
        #[arg(long, help = "Print claims as JSON (machine-readable)")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum MaintenanceCommand {
    #[command(about = "Read repository and worktree scoped maintenance evidence")]
    Evidence {
        #[arg(long)]
        repository: String,
        #[arg(long)]
        worktree: PathBuf,
        #[arg(long)]
        branch: String,
        #[arg(long = "head", required = true)]
        heads: Vec<String>,
        #[command(flatten)]
        absence: maintenance_evidence::Absence,
        #[arg(long, required = true)]
        json: bool,
    },
    #[command(about = "Fence new Coven writers and begin draining existing writers")]
    Acquire {
        #[arg(help = "Stable owner id, usually supplied by the coordinating client")]
        owner: String,
        #[arg(
            long,
            default_value_t = 0,
            help = "Wait up to this many milliseconds for existing writers to drain"
        )]
        wait_ms: u64,
        #[arg(long, help = "Print the owner fence and writer state as JSON")]
        json: bool,
    },
    #[command(about = "Renew an existing maintenance owner lease")]
    Heartbeat {
        owner: String,
        generation: String,
        #[arg(long, help = "Print the owner fence and writer state as JSON")]
        json: bool,
    },
    #[command(about = "Release an existing maintenance owner fence")]
    Release { owner: String, generation: String },
    #[command(about = "Show the maintenance owner and active writer intents")]
    Status {
        #[arg(long, help = "Print state as JSON")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum DispatchCommand {
    #[command(
        about = "Release the project root of a dispatched session that is orphaned and will not settle"
    )]
    Release {
        #[arg(help = "Dispatched session id, or a unique prefix of one")]
        session_id: String,
    },
}

#[derive(Subcommand, Debug)]
enum HooksCommand {
    #[command(about = "Install pre-commit and pre-push protocol hooks")]
    Install,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InteractiveShellRoute {
    Chat,
    PlainCast,
}

/// Compose the `coven --version` line. Pure: takes the resolved installed
/// engine version (None = not installed) so it's unit-testable.
fn version_line(coven_desc: &str, installed_engine: Option<&str>, pinned: &str) -> String {
    match installed_engine {
        Some(v) => format!("coven {coven_desc} (engine coven-code {v}, pinned {pinned})"),
        None => format!("coven {coven_desc} (engine not installed, pinned {pinned})"),
    }
}

pub fn run() -> Result<()> {
    // Raw-args intercept: if the sole top-level argument is --version or -V,
    // print the composed version line (coven version + installed/pinned engine)
    // and exit immediately. This must precede Cli::parse() because clap's
    // compile-time version attribute can't include the runtime engine version.
    // We only intercept when --version/-V is the SOLE argument so that
    // passthrough commands like `coven code --version` reach the engine.
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.len() == 1 && (args[0] == "--version" || args[0] == "-V") {
            let coven_desc = env!("COVEN_VERSION_DESC");
            let installed = engine::resolve().map(|r| {
                engine::engine_version(&r.path)
                    .map(|(a, b, c)| format!("{a}.{b}.{c}"))
                    .unwrap_or_else(|_| "unknown".to_owned())
            });
            let pinned = engine::pinned_version();
            println!("{}", version_line(coven_desc, installed.as_deref(), pinned));
            std::process::exit(0);
        }
    }

    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(result) = help::maybe_run_from_raw_args(&raw_args) {
        result?;
        return Ok(());
    }

    let cli = Cli::parse().validate().unwrap_or_else(|error| error.exit());
    // Offline handshake and discovery must never initialize the state lock.
    if matches!(&cli.command, Some(Command::Mcp)) {
        return familiar_mcp::run();
    }
    if matches!(
        &cli.command,
        Some(Command::Doctor {
            compatibility: true,
            ..
        })
    ) {
        return runtime_compatibility::run();
    }
    if let Some(Command::Bootstrap { json }) = &cli.command {
        return bootstrap::run(*json);
    }
    // This diagnostic must not create COVEN_HOME through the shared state lock
    // or read settings contents during startup. Run it before normal state initialization.
    if matches!(&cli.command, Some(Command::Setup { .. })) {
        match run_cli(cli) {
            Ok(()) => return Ok(()),
            Err(error) if error.downcast_ref::<SetupIncomplete>().is_some() => {
                std::process::exit(1);
            }
            Err(error) => {
                eprintln!("Error: {error:#}");
                std::process::exit(1);
            }
        }
    }
    // Peer commands are independent of the desktop profile. Client commands
    // acquire their state through the daemon, including its existing startup gate.
    if matches!(&cli.command, Some(Command::Host { .. })) {
        return run_cli(cli);
    }
    if matches!(
        &cli.command,
        Some(Command::Config {
            command: ConfigCommand::Paths { .. }
        })
    ) || matches!(
        &cli.command,
        Some(Command::Automations {
            command: AutomationsCommand::Doctor { .. }
                | AutomationsCommand::Conformance { .. }
                | AutomationsCommand::ScopedReadRelay
                | AutomationsCommand::ApiKey { .. }
                | AutomationsCommand::Leases { .. }
                | AutomationsCommand::Events { .. }
                | AutomationsCommand::Status { .. }
                | AutomationsCommand::Occurrence { .. }
                | AutomationsCommand::Run { .. }
                | AutomationsCommand::Attempts { .. }
                | AutomationsCommand::Explain { .. }
                | AutomationsCommand::Schedule { .. }
                | AutomationsCommand::Reconcile { .. }
                | AutomationsCommand::Cancel { .. }
                | AutomationsCommand::Retry { .. }
        })
    ) || matches!(
        &cli.command,
        Some(Command::Ward {
            command: WardCommand::AuditCensus { .. }
        })
    ) {
        return run_cli(cli);
    }
    // The process supervisor is a native provider primitive, not a normal
    // stateful Coven command. It must establish target containment before any
    // settings/state initialization can create threads or block on a profile
    // lock. Its first stderr line is the machine-readable admission result.
    if let Some(Command::ProcessSupervisor { protocol }) = &cli.command {
        if pty_runner::run_process_supervisor(protocol).is_err() {
            std::process::exit(70);
        }
        unreachable!("process supervisor exits with its target status");
    }

    if let Some(Command::MobileGatewayWorker { protocol, home }) = &cli.command {
        if let Err(error) = mobile_memory::gateway::process::run_worker(protocol, home) {
            eprintln!("coven mobile worker failed: {error:#}");
            std::process::exit(70);
        }
        unreachable!("mobile worker exits after native authority cleanup");
    }

    let loaded =
        settings::user_settings_path().as_deref().and_then(|path| {
            match settings::load_from(path) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("coven: ignoring settings ({}): {err:#}", path.display());
                    None
                }
            }
        });
    settings::init_cached(loaded);

    // Resolve --color before anything renders: theme::mode() caches on
    // first use, so the override must be recorded ahead of any output.
    theme::set_color_choice(match cli.color.as_str() {
        "always" => theme::ColorChoice::Always,
        "never" => theme::ColorChoice::Never,
        _ => theme::ColorChoice::Auto,
    });
    // Resolve the light/dark appearance here too, for the same reason and
    // one step further: `theme::appearance()` deliberately does no detection
    // of its own, because it is first touched deep inside rendering and
    // probing a terminal background is not safe to do there.
    theme::set_appearance(theme::detect_appearance(match cli.theme.as_str() {
        "light" => theme::AppearanceChoice::Light,
        "dark" => theme::AppearanceChoice::Dark,
        _ => theme::AppearanceChoice::Auto,
    }));
    let restores_mobile = matches!(
        &cli.command,
        Some(Command::Memory {
            command: Some(MemoryCommand::Mobile {
                command: MobileMemoryCommand::Restore {
                    command: MobileRestoreCommand::Install { .. }
                }
            }),
            ..
        })
    );
    let _state_lock = if matches!(&cli.command, Some(Command::Reset { .. })) || restores_mobile {
        None
    } else {
        Some(state_lock::acquire_shared(&coven_home_dir()?)?)
    };
    if let Err(error) = run_cli(cli) {
        // A user-initiated cancellation is a neutral outcome, not a failure:
        // print it in plain voice (no `Error:` prefix) but keep a nonzero
        // exit so scripts can still branch on it.
        if let Some(cancelled) = error.downcast_ref::<Cancelled>() {
            eprintln!("{}", cancelled.0);
            std::process::exit(1);
        }
        if error.downcast_ref::<SetupIncomplete>().is_some() {
            std::process::exit(1);
        }
        // `--json` commands that already printed their error as JSON.
        if error
            .downcast_ref::<familiar_create::ReportedAsJson>()
            .is_some()
        {
            std::process::exit(1);
        }
        // Mission commands print their result as JSON before choosing a status.
        if let Some(exit) = error.downcast_ref::<missions_cli::MissionsExit>() {
            std::process::exit(exit.0);
        }
        if let Some(reset_error) = error.downcast_ref::<reset::ResetError>() {
            eprintln!("Error: {reset_error}");
            std::process::exit(reset_error.exit_code());
        }
        eprintln!("Error: {error:#}");
        std::process::exit(1);
    }
    Ok(())
}

/// A user chose to stop (answered "no" at a confirmation, aborted a flow).
/// `main` prints its message without the `Error:` prefix so a deliberate
/// cancel doesn't read as a crash; the exit code stays nonzero.
#[derive(Debug)]
struct Cancelled(String);

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Cancelled {}

#[derive(Debug)]
struct SetupIncomplete;

impl std::fmt::Display for SetupIncomplete {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("setup did not complete")
    }
}

impl std::error::Error for SetupIncomplete {}

fn run_cli(cli: Cli) -> Result<()> {
    if cli.command.is_none() && !cli.prompt.is_empty() {
        return run_bare_prompt(&cli.prompt);
    }

    match cli.command {
        Some(Command::Mcp) => familiar_mcp::run(),
        None | Some(Command::Chat) => run_shared_interactive_shell(false, None),
        Some(Command::Tui { native, browser }) => run_shared_interactive_shell(native, browser),
        Some(Command::Doctor { json, .. }) => run_doctor(json),
        Some(Command::Bootstrap { json }) => bootstrap::run(json),
        Some(Command::Setup {
            provider,
            verify,
            verify_only,
            report_json,
        }) => run_setup_command(provider, verify, verify_only, report_json),
        Some(Command::Config {
            command: ConfigCommand::Paths { json },
        }) => {
            if !json {
                bail!("`coven config paths` requires `--json`");
            }
            config_paths::print_json()
        }
        Some(Command::Completions { shell }) => {
            let mut command = help::completion_command();
            clap_complete::generate(shell, &mut command, "coven", &mut io::stdout().lock());
            Ok(())
        }
        Some(Command::Adapter { command }) => run_adapter_command(command),
        Some(Command::Engine { command }) => run_engine_command(command),
        Some(Command::Host { castle, command }) => host_cli::run(castle, command),
        Some(Command::Daemon { command }) => run_daemon_command(command),
        Some(Command::ProcessSupervisor { .. }) => {
            unreachable!("process supervisor runs before state initialization")
        }
        Some(Command::MobileGatewayWorker { .. }) => {
            unreachable!("mobile gateway worker runs before state initialization")
        }
        Some(Command::Ward { command }) => run_ward_command(command),
        Some(Command::FamiliarLedger { command }) => familiar_cli::run(command),
        Some(Command::Executor { command }) => run_executor_command(command),
        Some(Command::Run {
            harness,
            prompt,
            cwd,
            title,
            detach,
            continue_session,
            labels,
            visibility,
            archive,
            familiars,
            context_admission,
            model,
            think,
            speed,
            fast_mode,
            max_turns,
            no_cache,
            permission,
            add_dir,
            write_scope,
            chat_workspace,
            stream_json,
            stream_json_input,
            retain_final_reply,
        }) => run_session(
            &harness,
            &prompt,
            cwd.as_deref(),
            title.as_deref(),
            detach,
            continue_session.as_deref(),
            labels,
            visibility.as_deref(),
            archive,
            familiars.familiar.as_deref(),
            familiars.caller_familiar.as_deref(),
            familiars.parent_session.as_deref(),
            model.as_deref(),
            think,
            speed.as_deref(),
            fast_mode,
            max_turns.map(std::num::NonZeroU32::get),
            no_cache,
            permission.as_deref(),
            add_dir,
            stream_json,
            stream_json_input,
            retain_final_reply,
            context_admission.as_deref(),
            write_scope.as_deref(),
            chat_workspace.chat_workspace_policy_v1.as_deref(),
            chat_workspace.chat_input_directory.as_deref(),
        ),
        Some(Command::Sessions {
            command,
            all,
            manage,
            plain,
            json,
        }) => match command {
            Some(SessionsCommand::Search {
                query,
                json: search_json,
            }) => run_sessions_search(&query, search_json),
            Some(SessionsCommand::Show {
                session_id,
                json: show_json,
            }) => observe::run_session_show(&session_id, show_json),
            Some(SessionsCommand::Events {
                session_id,
                after_seq,
                limit,
                json: events_json,
            }) => observe::run_session_events(&session_id, after_seq, limit, events_json),
            Some(SessionsCommand::Log {
                session_id,
                json: log_json,
            }) => observe::run_session_log(&session_id, log_json),
            None => tui::sessions::run_command(all, manage, plain, json),
        },
        Some(Command::Status { json }) => observe::run_status(json),
        Some(Command::Familiars {
            command: Some(command),
            ..
        }) => familiar_create::run(command),
        Some(Command::Familiars {
            command: None,
            id,
            json,
        }) => observe::run_familiars(id.as_deref(), json),
        Some(Command::EvalLoop { command }) => run_eval_loop_command(command),
        Some(Command::Skills { json }) => observe::run_skills(json),
        Some(Command::Device { command }) => match command {
            DeviceCommand::List { json } => mobile_memory::device::run_list(json),
            DeviceCommand::Inspect { device, json } => {
                mobile_memory::device::run_inspect(&device, json)
            }
            DeviceCommand::Rename { device, name } => {
                mobile_memory::device::run_rename(&device, &name)
            }
            DeviceCommand::Suspend { device } => mobile_memory::device::run_suspend(&device),
            DeviceCommand::Resume { device } => mobile_memory::device::run_resume(&device),
            DeviceCommand::Revoke { device, reason } => {
                mobile_memory::device::run_revoke(&device, reason.into())
            }
            DeviceCommand::Grant {
                command:
                    DeviceGrantCommand::Reissue {
                        device,
                        scope,
                        minimum_assurance,
                        require_fresh_user_verification_for,
                        expires_in_days,
                        direct_only,
                    },
            } => mobile_memory::device::run_reissue_grant(
                &device,
                canonical_device_scopes(scope)?,
                minimum_assurance.into(),
                canonical_device_scopes(require_fresh_user_verification_for)?,
                expires_in_days,
                direct_only,
            ),
            DeviceCommand::Rotate {
                old_device,
                replacement_device,
            } => mobile_memory::device::run_rotate(&old_device, &replacement_device),
            DeviceCommand::Introduce { request, yes } => {
                mobile_memory::enrollment::run_introduce(&request, yes)
            }
            DeviceCommand::Recover {
                request,
                root_key,
                yes,
            } => mobile_memory::recovery::run_recover(&request, &root_key, yes),
            DeviceCommand::Attestation { command } => match command {
                AttestationCommand::Show { json } => {
                    mobile_memory::attestation::run_trust_show(json)
                }
                AttestationCommand::AddAndroidRoot { certificate } => {
                    mobile_memory::attestation::run_trust_add_android_root(&certificate)
                }
                AttestationCommand::AddOfficialAndroidApp {
                    package,
                    signature_digest,
                } => mobile_memory::attestation::run_trust_add_official_android_app(
                    &package,
                    &signature_digest,
                ),
                AttestationCommand::AddAppleRoot { certificate } => {
                    mobile_memory::attestation::run_trust_add_apple_root(&certificate)
                }
                AttestationCommand::AddOfficialAppleApp { team_id, bundle_id } => {
                    mobile_memory::attestation::run_trust_add_official_apple_app(
                        &team_id, &bundle_id,
                    )
                }
                AttestationCommand::Clear => mobile_memory::attestation::run_trust_clear(),
            },
            DeviceCommand::Passkey { command } => match command {
                PasskeyCommand::Register {
                    registration,
                    assertion,
                    root_key,
                    yes,
                } => {
                    mobile_memory::passkey::run_register(&registration, &assertion, &root_key, yes)
                }
                PasskeyCommand::List { json } => mobile_memory::passkey::run_list(json),
            },
            DeviceCommand::OwnerRoot { command } => match command {
                OwnerRootCommand::Generate { out } => {
                    mobile_memory::policy_cli::run_generate_owner_root(&out)
                }
                OwnerRootCommand::Rotate {
                    root_key,
                    new_root_key,
                    yes,
                } => mobile_memory::policy_cli::run_rotate_root(&root_key, &new_root_key, yes),
            },
            DeviceCommand::IntroductionPolicy { command } => match command {
                IntroductionPolicyCommand::Show { json } => {
                    mobile_memory::policy_cli::run_show(json)
                }
                IntroductionPolicyCommand::Install(args) => {
                    args.into_change(mobile_memory::policy_cli::PolicyChangeKind::Install)
                }
                IntroductionPolicyCommand::Replace(args) => {
                    args.into_change(mobile_memory::policy_cli::PolicyChangeKind::Replace)
                }
            },
        },
        Some(Command::Memory { command, json }) => match command {
            Some(MemoryCommand::Open) => memory_dashboard::run_open(),
            Some(MemoryCommand::Mobile { command }) => match command {
                MobileMemoryCommand::Restore { command } => match command {
                    MobileRestoreCommand::Install {
                        authority,
                        snapshot_home,
                        installation_fingerprint,
                        operation_id,
                        json,
                    } => mobile_memory::transport::storage::v2::restore::run_install(
                        &authority,
                        &snapshot_home,
                        &installation_fingerprint,
                        operation_id,
                        json,
                    ),
                    MobileRestoreCommand::Export { output, json } => {
                        mobile_memory::transport::storage::v2::restore::run_export(&output, json)
                    }
                },
                MobileMemoryCommand::Relay { command } => match command {
                    MobileRelayCommand::Add {
                        endpoint,
                        ca_certificate,
                    } => mobile_memory::relay::run_add(&endpoint, &ca_certificate),
                    MobileRelayCommand::Remove { endpoint } => {
                        mobile_memory::relay::run_remove(&endpoint)
                    }
                    MobileRelayCommand::Enable => mobile_memory::relay::run_enable(),
                    MobileRelayCommand::Disable => mobile_memory::relay::run_disable(),
                    MobileRelayCommand::Reset { yes } => mobile_memory::relay::run_reset(yes),
                    MobileRelayCommand::Status { json } => mobile_memory::relay::run_status(json),
                },
                MobileMemoryCommand::Enable { bind, endpoint } => {
                    mobile_memory::run_enable(bind, &endpoint)
                }
                MobileMemoryCommand::Disable {
                    forget_devices,
                    confirm_forget_devices,
                } => mobile_memory::run_disable(forget_devices, confirm_forget_devices),
                MobileMemoryCommand::Status { json } => mobile_memory::run_status(json),
                MobileMemoryCommand::Pair => mobile_memory::run_pair(),
                MobileMemoryCommand::Devices { command, json } => match command {
                    Some(MobileDeviceCommand::Revoke { device_id }) => {
                        mobile_memory::run_revoke_device(device_id)
                    }
                    None => mobile_memory::run_devices(json),
                },
            },
            Some(MemoryCommand::Import {
                familiar,
                source,
                openclaw_root,
                apply,
                json,
            }) => memory_import::run_import(
                &familiar,
                source.into(),
                openclaw_root.as_deref(),
                apply,
                json,
            ),
            Some(MemoryCommand::Restore {
                familiar,
                bundle,
                json,
            }) => memory_import::run_restore(&familiar, &bundle, json),
            None => observe::run_memory(json),
        },
        Some(Command::Research { json }) => observe::run_research(json),
        Some(Command::Calls {
            id,
            session,
            familiar,
            json,
        }) => observe::run_calls(id.as_deref(), session.as_deref(), familiar.as_deref(), json),
        Some(Command::Hub { command }) => match command {
            HubCommand::Status { json } => observe::run_hub_status(json),
            HubCommand::Nodes { id, json } => observe::run_hub_nodes(id.as_deref(), json),
            HubCommand::Jobs { id, state, json } => {
                observe::run_hub_jobs(id.as_deref(), state.as_deref(), json)
            }
            HubCommand::Dispatch { job_id, json } => observe::run_hub_dispatch(&job_id, json),
            HubCommand::Routing { json } => observe::run_hub_routing(json),
        },
        Some(Command::Scheduler { command }) => match command {
            SchedulerCommand::Decision { id, json } => observe::run_scheduler_decision(&id, json),
            SchedulerCommand::Loop { loop_id, json } => observe::run_scheduler_loop(&loop_id, json),
        },
        Some(Command::Automations { command }) => run_automations_command(command),
        Some(Command::Missions {
            command,
            expected_principal,
        }) => missions_cli::run(command, expected_principal),
        Some(Command::Travel { command }) => match command {
            TravelCommand::State {
                client,
                profile,
                json,
            } => observe::run_travel_state(&client, profile.as_deref(), json),
        },
        Some(Command::Logs { command }) => run_logs_command(command),
        Some(Command::Vacuum) => run_vacuum_command(),
        Some(Command::Reset {
            feature,
            all,
            list_features,
            apply,
            dry_run: _,
            json,
        }) => reset::run(
            reset::ResetRequest {
                features: &feature,
                all,
                apply,
                json,
            },
            list_features,
        ),
        Some(Command::Wt {
            branch,
            list,
            json,
            doctor,
            prune_merged,
            prune_stale,
        }) => parallel_protocol::run_wt_command(
            branch.as_deref(),
            list,
            json,
            doctor,
            prune_merged,
            prune_stale,
        ),
        Some(Command::Claim { command }) => match command {
            ClaimCommand::Acquire { branch } => parallel_protocol::claim_acquire(&branch),
            ClaimCommand::Release { branch } => parallel_protocol::claim_release(&branch),
            ClaimCommand::Heartbeat { branch } => parallel_protocol::claim_heartbeat(&branch),
            ClaimCommand::Canary { branch } => parallel_protocol::claim_canary(&branch),
            ClaimCommand::Status { json } => parallel_protocol::claim_status(json),
        },
        Some(Command::Maintenance { command }) => run_maintenance_command(command),
        Some(Command::Hooks { command }) => match command {
            HooksCommand::Install => parallel_protocol::hooks_install(),
        },
        Some(Command::Attach { session_id }) => attach_session(&session_id),
        Some(Command::Summon { session_id }) => summon_session_command(&session_id),
        Some(Command::Archive { session_id }) => archive_session_command(&session_id),
        Some(Command::Sacrifice { session_id, yes }) => sacrifice_session_command(&session_id, yes),
        Some(Command::Kill { session_id }) => kill_session_command(&session_id),
        Some(Command::Dispatch {
            command: DispatchCommand::Release { session_id },
        }) => release_dispatch_command(&coven_home_dir()?, &session_id),
        Some(Command::Patch {
            name,
            issue,
            repo,
            harness,
            verify,
            non_interactive,
            dry_run,
            keep_session,
        }) => run_patch(
            name,
            issue,
            repo,
            harness,
            verify,
            non_interactive,
            dry_run,
            keep_session,
        ),
        Some(Command::Pc { command }) => pc::run_pc_command(command),
        Some(Command::Auth { args }) => run_auth_command(&args),
        Some(Command::Models { args }) => run_engine_passthrough(Some("models"), &args),
        Some(Command::Acp { args }) => run_engine_passthrough(Some("acp"), &args),
        Some(Command::Code { args }) => run_engine_passthrough(None, &args),
    }
}

fn run_setup_command(
    provider: setup::Selector,
    verify: bool,
    verify_only: bool,
    report_json: Option<PathBuf>,
) -> Result<()> {
    let providers = [
        setup::codex::descriptor(),
        setup::claude::descriptor(),
        setup::copilot::descriptor(),
    ];
    let mode = if verify_only {
        setup::SetupMode::VerifyOnly
    } else if verify {
        setup::SetupMode::LoginAndVerify
    } else {
        setup::SetupMode::Login
    };
    let options = setup::SetupOptions {
        selector: provider,
        mode,
        timeout: Duration::from_secs(300),
        report_json,
        candidate_commit: setup_candidate_commit(),
    };
    let discovery = setup::SystemExecutableDiscovery::from_environment();
    let terminal = setup::SystemTerminalState;
    let mut confirmer = setup::SystemConfirmer;
    let clock = setup::SystemClock::new();
    let mut launcher = setup::SystemProcessLauncher;
    let mut runtime = setup::SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    let summary = setup::run_setup(&options, &providers, &mut runtime)?;
    setup::render_human(&summary, &mut io::stdout().lock())?;
    if summary.completed() {
        Ok(())
    } else {
        // A closed diagnostic stream must not replace the setup outcome.
        let _ = setup::render_recovery(&summary, &mut io::stderr().lock());
        Err(anyhow::Error::new(SetupIncomplete))
    }
}

fn setup_candidate_commit() -> String {
    // Release authorization scans each native binary for this literal as one
    // contiguous run of bytes. Without the barrier, x86_64-apple-darwin lowers
    // the copy to `movabs` immediates and the literal never appears whole (#1672).
    std::hint::black_box(env!("COVEN_BUILD_COMMIT")).to_owned()
}

fn run_eval_loop_command(command: EvalLoopCommand) -> Result<()> {
    use eval_loop_cli as elc;
    fn resolve(target: &EvalLoopTarget) -> Result<(PathBuf, String)> {
        let ws = elc::resolve_workspace(target.workspace.clone(), target.familiar.clone())?;
        Ok((ws, target.track.clone()))
    }
    let outcome = match command {
        EvalLoopCommand::Init { target, test_pct } => {
            let (ws, track) = resolve(&target)?;
            elc::init(&ws, &track, test_pct)?
        }
        EvalLoopCommand::Noise { command } => match command {
            EvalLoopNoiseCommand::Start { target, runs } => {
                let (ws, track) = resolve(&target)?;
                elc::noise_start(&ws, &track, runs)?
            }
            EvalLoopNoiseCommand::Finalize { target } => {
                let (ws, track) = resolve(&target)?;
                elc::noise_finalize(&ws, &track)?
            }
        },
        EvalLoopCommand::Begin {
            target,
            from_run_json,
            ack_unreviewed,
        } => {
            let (ws, track) = resolve(&target)?;
            elc::begin(&ws, &track, from_run_json, ack_unreviewed)?
        }
        EvalLoopCommand::Cases { target, split } => {
            let (ws, track) = resolve(&target)?;
            elc::cases(&ws, &track, &split)?
        }
        EvalLoopCommand::Decide { target } => {
            let (ws, track) = resolve(&target)?;
            elc::decide(&ws, &track)?
        }
        EvalLoopCommand::Ack { target } => {
            let (ws, track) = resolve(&target)?;
            elc::ack(&ws, &track)?
        }
        EvalLoopCommand::Status { target, last } => {
            let (ws, track) = resolve(&target)?;
            elc::status(&ws, &track, last)?
        }
    };
    let mut stdout = io::stdout().lock();
    writeln!(
        stdout,
        "{}",
        serde_json::to_string_pretty(&outcome.to_json())?
    )?;
    stdout.flush()?;
    if outcome.is_refused() {
        std::process::exit(elc::EXIT_REFUSED);
    }
    Ok(())
}

fn maintenance_participant_from_value(
    value: Option<&str>,
) -> Result<Option<maintenance_gate::WriterParticipant>> {
    value
        .map(maintenance_gate::WriterParticipant::decode)
        .transpose()
}

fn maintenance_participant_from_env_value(
    value: std::result::Result<String, VarError>,
) -> Result<Option<maintenance_gate::WriterParticipant>> {
    match value {
        Ok(value) => maintenance_participant_from_value(Some(&value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => {
            anyhow::bail!("COVEN_MAINTENANCE_PARTICIPANT must be valid UTF-8")
        }
    }
}

fn run_maintenance_command(command: MaintenanceCommand) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let gate = maintenance_gate::MaintenanceGate::discover(&cwd)?;
    match command {
        MaintenanceCommand::Evidence {
            repository,
            worktree,
            branch,
            heads,
            absence,
            json: _,
        } => {
            maintenance_evidence::Scope::verify(&cwd, repository, worktree, branch, heads, absence)?
                .print_report()
        }
        MaintenanceCommand::Status { json } => {
            let status = gate.status()?;
            render_maintenance_status(&status, json)
        }
        MaintenanceCommand::Acquire {
            owner,
            wait_ms,
            json,
        } => {
            let participant = maintenance_participant_from_env_value(std::env::var(
                maintenance_gate::MAINTENANCE_PARTICIPANT_ENV,
            ))?;
            let mut lease = gate.acquire_owner(owner, participant)?;
            let deadline = std::time::Instant::now() + Duration::from_millis(wait_ms);
            let mut status = lease.refresh_phase()?;
            while !status.writers.is_empty() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(25));
                status = lease.refresh_phase()?;
            }
            if json {
                println!("{}", serde_json::to_string(&status)?);
            } else {
                let owner = status.owner.expect("owner lease remains present");
                println!(
                    "maintenance {} generation {} until {}",
                    match owner.phase {
                        maintenance_gate::OwnerPhase::Held => "held",
                        maintenance_gate::OwnerPhase::Draining => "draining",
                    },
                    owner.generation,
                    owner.expires_at
                );
                if !status.writers.is_empty() {
                    println!("waiting for {} writer intent(s)", status.writers.len());
                }
            }
            Ok(())
        }
        MaintenanceCommand::Heartbeat {
            owner,
            generation,
            json,
        } => {
            let status = gate.heartbeat_owner(&owner, &generation)?;
            render_maintenance_status(&status, json)
        }
        MaintenanceCommand::Release { owner, generation } => {
            gate.release_owner(&owner, &generation)?;
            println!("released maintenance fence for {owner}");
            Ok(())
        }
    }
}

fn render_maintenance_status(status: &maintenance_gate::GateStatus, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(status)?);
        return Ok(());
    }
    match &status.owner {
        Some(owner) => println!(
            "owner: {} ({:?}, generation {}, expires {})",
            owner.owner_id, owner.phase, owner.generation, owner.expires_at
        ),
        None => println!("owner: none"),
    }
    if status.writers.is_empty() {
        println!("writers: none");
    } else {
        for writer in &status.writers {
            println!(
                "writer: {} {} until {}",
                writer.kind, writer.id, writer.expires_at
            );
        }
    }
    Ok(())
}

fn acquire_session_writer(
    project_root: &Path,
    kind: &str,
) -> Result<Option<maintenance_gate::WriterLease>> {
    let gate = maintenance_gate::MaintenanceGate::discover_optional(project_root)?;
    match gate {
        Some(gate) => gate
            .acquire_writer(format!("{}-{}", kind, Uuid::new_v4()), kind)
            .map(Some),
        None => Ok(None),
    }
}

fn apply_maintenance_participant(
    command: &mut pty_runner::HarnessCommand,
    writer: Option<&maintenance_gate::WriterLease>,
) -> Result<()> {
    if let Some(writer) = writer {
        command.set_environment_override(
            maintenance_gate::MAINTENANCE_PARTICIPANT_ENV,
            Some(writer.participant_capability()?),
        );
    }
    Ok(())
}

fn run_bare_prompt(prompt: &[String]) -> Result<()> {
    // The bare-prompt catch-all swallows anything clap doesn't recognize, so
    // it has to do its own front-door validation: reject stray flags, catch
    // near-miss subcommand typos, and refuse to launch a harness when nobody
    // is at the terminal to confirm or cancel the cast.
    if let Some(first) = prompt.first() {
        if first.starts_with('-') {
            anyhow::bail!(
                "unrecognized flag `{first}`; run `coven --help` to see available flags and commands"
            );
        }
    }
    if let [token] = prompt {
        if let Some(suggestion) = near_miss_subcommand(token) {
            anyhow::bail!(
                "unrecognized subcommand `{token}`; did you mean `coven {suggestion}`? \
                 (to run `{token}` as a task instead, use `coven run <harness> \"{token}\"`)"
            );
        }
    }
    if !io::stdin().is_terminal() {
        anyhow::bail!(
            "refusing to cast without an interactive terminal to confirm the plan; \
             use `coven run <harness> \"<task>\"` for scripted runs"
        );
    }
    let prompt = joined_prompt(prompt)?;
    tui::shell::run_cast_spell(&prompt)
}

/// Suggest a subcommand (or alias) within a small edit distance of the given
/// word. Guards the bare-prompt catch-all: without this, `coven sesions`
/// would be cast as an AI task instead of surfacing a typo.
fn near_miss_subcommand(word: &str) -> Option<String> {
    use clap::CommandFactory;
    let needle = word.to_ascii_lowercase();
    let mut best: Option<(usize, String)> = None;
    for subcommand in Cli::command().get_subcommands() {
        let names = std::iter::once(subcommand.get_name().to_string())
            .chain(subcommand.get_all_aliases().map(str::to_string));
        for name in names {
            let threshold = if name.len() <= 4 { 1 } else { 2 };
            let distance = edit_distance(&needle, &name);
            if distance > 0
                && distance <= threshold
                && best.as_ref().is_none_or(|(d, _)| distance < *d)
            {
                best = Some((distance, name));
            }
        }
    }
    best.map(|(_, name)| name)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, &ca) in a.iter().enumerate() {
        let mut current = vec![i + 1];
        for (j, &cb) in b.iter().enumerate() {
            let substitution = previous[j] + usize::from(ca != cb);
            current.push(substitution.min(previous[j + 1] + 1).min(current[j] + 1));
        }
        previous = current;
    }
    previous[b.len()]
}

fn redact_session_id(session_id: &str) -> String {
    let mut chars = session_id.chars();
    let prefix: String = chars.by_ref().take(8).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn run_sessions_search(query: &str, json: bool) -> Result<()> {
    let store_path = coven_store_path()?;
    let conn = store::open_store(&store_path)?;

    // Lazily ingest external-session transcripts (e.g. coven-code TUI sessions)
    // so they become searchable. This is a one-time cost per session: once
    // `transcript_indexed_at` is set the ingest function is a no-op.
    let coven_home = coven_home_dir()?;
    let now = UtcTime::now().nanos_z();
    let mut ingest_warned = false;
    match store::list_uningest_external_sessions(&conn) {
        Ok(pending) => {
            for (session_id, _transcript_path) in pending {
                if let Err(e) =
                    store::ingest_external_transcript(&conn, &session_id, &coven_home, &now)
                {
                    // Best-effort: a failure on one session must not abort the search.
                    eprintln!(
                        "warning: run_sessions_search: failed to ingest transcript for session \
                         {}: {e}",
                        redact_session_id(&session_id)
                    );
                    ingest_warned = true;
                }
            }
        }
        Err(e) => {
            // Non-fatal: fall through to search without transcript data.
            eprintln!("warning: run_sessions_search: failed to list un-ingested sessions: {e}");
            ingest_warned = true;
        }
    }
    if ingest_warned {
        eprintln!(
            "note: fresh TUI session transcripts may not be searchable until ingest completes; \
             rerun the search in a moment"
        );
    }

    let hits = store::search_events(&conn, query)?;

    if json {
        // Serialize the Vec<SearchHit> directly — SearchHit derives Serialize.
        let serialized = serde_json::to_string(&hits).context("failed to serialize search hits")?;
        println!("{serialized}");
        return Ok(());
    }

    if hits.is_empty() {
        println!("No matches for `{query}`.");
        return Ok(());
    }

    for hit in &hits {
        println!(
            "{}  {}  [{}]  {}",
            hit.created_at,
            redact_session_id(&hit.session_id),
            hit.kind,
            hit.snippet
        );
    }
    Ok(())
}

fn run_shared_interactive_shell(
    explicit_native: bool,
    browser: Option<Option<coven_workspace::reader::github::Project>>,
) -> Result<()> {
    let native = browser.is_some()
        || explicit_native
        || tui_opt_in_enabled(std::env::var("COVEN_NATIVE_TUI").ok().as_deref());
    let stdin_is_terminal = io::stdin().is_terminal();
    let stdout_is_terminal = io::stdout().is_terminal();

    if !native && tui_opt_in_enabled(std::env::var("COVEN_LEGACY_TUI").ok().as_deref()) {
        eprintln!("{}", legacy_tui_warning_message(target_shell()));
        return match interactive_shell_route(stdin_is_terminal, stdout_is_terminal) {
            InteractiveShellRoute::Chat => tui::chat::run_chat(),
            InteractiveShellRoute::PlainCast => tui::shell::run(),
        };
    }

    if !(stdin_is_terminal && stdout_is_terminal) {
        anyhow::bail!(
            "the interactive Coven UI needs a real terminal (stdin/stdout are not TTYs).\n\
             Try instead: coven doctor · coven sessions --plain · coven run <harness> \"<task>\""
        );
    }

    if native {
        return tui::chat::start(browser);
    }

    match coven_code_binary() {
        Some(binary) => try_delegate_to_coven_code(&binary),
        None => {
            let offer = should_offer_auto_install(
                false,
                stdin_is_terminal,
                stdout_is_terminal,
                io::stderr().is_terminal(),
                auto_install_opted_out(),
            );
            if offer {
                match prompt_and_install_engine()? {
                    Some(path) => try_delegate_to_coven_code(&path),
                    None => Err(missing_coven_code_error()),
                }
            } else {
                Err(missing_coven_code_error())
            }
        }
    }
}

/// Whether to offer auto-installing the engine. Interactive only, and never
/// when an engine is already present or the user opted out.
fn should_offer_auto_install(
    engine_present: bool,
    stdin_tty: bool,
    stdout_tty: bool,
    stderr_tty: bool,
    opt_out: bool,
) -> bool {
    !engine_present && stdin_tty && stdout_tty && stderr_tty && !opt_out
}

/// `COVEN_NO_AUTO_INSTALL=1` (or `=true`) disables the first-run install prompt
/// (used by CI and non-interactive automation).
fn auto_install_opted_out() -> bool {
    matches!(
        std::env::var("COVEN_NO_AUTO_INSTALL").as_deref(),
        Ok("1") | Ok("true")
    )
}

fn confirm_engine_install(mut input: impl BufRead, mut prompt: impl Write) -> io::Result<bool> {
    writeln!(
        prompt,
        "The Coven engine is required for the interactive UI and isn't installed yet."
    )?;
    write!(prompt, "Download and install it now (~40 MB)? [Y/n] ")?;
    prompt.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    // EOF can return zero bytes or an unterminated partial answer. Only
    // pressing Enter submits a choice, including the advertised default.
    let Some(line) = answer.strip_suffix('\n') else {
        return Ok(false);
    };
    let choice = line.trim();
    Ok(choice.is_empty() || choice.eq_ignore_ascii_case("y") || choice.eq_ignore_ascii_case("yes"))
}

/// Ask the user (on a known-TTY) whether to install the engine now. Returns
/// the installed binary path on yes, `None` if the user declined. Propagates
/// install errors.
fn prompt_and_install_engine() -> Result<Option<PathBuf>> {
    if confirm_engine_install(io::stdin().lock(), io::stderr().lock())? {
        let (os, arch) = engine_install::current_platform()?;
        let artifact = engine_install::artifact_name(os, arch);
        let version = engine::pinned_version();
        let expected_sha256 = engine::pinned_sha256(&artifact).with_context(|| {
            format!(
                "no pinned checksum for Coven engine {version} ({artifact}); \
                 refusing to auto-install an unverified engine"
            )
        })?;
        let (path, _) = engine_install::install(version, expected_sha256, false, true)?;
        Ok(Some(path))
    } else {
        Ok(None)
    }
}

/// Build a single, user-actionable error for the missing-coven-code case.
fn missing_coven_code_error() -> anyhow::Error {
    anyhow!(missing_coven_code_error_message(target_shell()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetShell {
    Posix,
    PowerShell,
}

fn target_shell() -> TargetShell {
    if cfg!(windows) {
        TargetShell::PowerShell
    } else {
        TargetShell::Posix
    }
}

fn missing_coven_code_error_message(shell: TargetShell) -> String {
    format!(
        "The Coven engine is required for the interactive Coven UI but was not found on PATH, \
         under ~/.coven/engine, or ~/.coven-code/bin.\n\n\
         Install it with:\n\
         {install}\n\n\
         If you need the legacy slash shell temporarily, run:\n\
         {legacy}\n\
         (the legacy shell will be removed in a future release.)",
        install = coven_code_install_instructions(shell),
        legacy = legacy_tui_instructions(shell),
    )
}

fn legacy_tui_warning_message(shell: TargetShell) -> String {
    format!(
        "coven: warning — COVEN_LEGACY_TUI is set; falling back to the legacy slash shell.\n\
         coven: the legacy shell is deprecated and will be removed in a future release.\n\
         coven: install coven-code to use the supported interactive UI:\n\
         {install}",
        install = coven_code_install_instructions(shell)
            .lines()
            .map(|line| format!("coven: {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn coven_code_install_instructions(shell: TargetShell) -> &'static str {
    match shell {
        TargetShell::Posix => {
            "  coven engine install\n  (manual: curl -fsSL https://github.com/OpenCoven/coven-code/releases/latest/download/install.sh | bash)"
        }
        TargetShell::PowerShell => {
            "  coven engine install\n  (manual: irm https://github.com/OpenCoven/coven-code/releases/latest/download/install.ps1 | iex)"
        }
    }
}

fn legacy_tui_instructions(shell: TargetShell) -> &'static str {
    match shell {
        TargetShell::Posix => "  COVEN_LEGACY_TUI=1 coven",
        TargetShell::PowerShell => {
            "  $env:COVEN_LEGACY_TUI = \"1\"\n  coven\n  Remove-Item Env:COVEN_LEGACY_TUI"
        }
    }
}

/// TUI environment switches take effect only when explicitly enabled.
fn tui_opt_in_enabled(value: Option<&str>) -> bool {
    matches!(value, Some("1") | Some("true"))
}

/// Locate the engine binary via the managed-engine resolver.
/// Kept as a thin shim so existing call sites don't churn.
fn coven_code_binary() -> Option<PathBuf> {
    engine::resolve().map(|resolved| resolved.path)
}

/// Build a `Command` for the engine binary with the standard parent-context
/// env. Callers add their own args.
fn engine_command(binary: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(binary);
    command.env("COVEN_PARENT", "coven");
    // Forward COVEN_HOME only when explicitly set; otherwise the engine derives
    // the same default from HOME/USERPROFILE that coven would.
    if let Some(home) = std::env::var_os("COVEN_HOME") {
        command.env("COVEN_HOME", home);
    }
    command
}

/// Run the engine command, replacing this process on unix (exec) or spawning
/// and propagating the exit code elsewhere. Returns only on failure.
fn exec_engine(mut command: std::process::Command) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = command.exec();
        Err(anyhow!("failed to exec coven-code: {err}"))
    }
    #[cfg(not(unix))]
    {
        let status = command
            .status()
            .map_err(|e| anyhow!("failed to launch coven-code: {e}"))?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

/// Exec the engine with an optional fixed leading subcommand plus user args.
/// Used for curated passthroughs (auth/models/acp) and the raw `code` hatch.
fn run_engine_passthrough(lead: Option<&str>, args: &[OsString]) -> Result<()> {
    if lead.is_none()
        && args
            .first()
            .is_some_and(|arg| arg == "update" || arg == "upgrade")
    {
        return engine_update::run_code(&args[1..]);
    }
    let engine = engine::require()?;
    let mut command = engine_command(&engine.path);
    if let Some(lead) = lead {
        command.arg(lead);
    }
    command.args(args);
    exec_engine(command)
}

/// Run the curated Coven Code auth entry point.
///
/// `auth login` is Anthropic OAuth, not a generic interactive credential
/// wizard. The engine correctly requires a registered OAuth client ID, but
/// checking it here prevents the wrapper from launching a browser-bound flow
/// that cannot succeed on a normal installation.
fn run_auth_command(args: &[OsString]) -> Result<()> {
    if auth_login_requested(args) && auth_help_requested(args) {
        // The pinned engine accepts raw auth args and would otherwise treat
        // `--help` as a login request, so answer this wrapper-level help here.
        println!("{}", login_usage());
        return Ok(());
    }

    if auth_login_requested(args)
        && !configured_oauth_client_id(
            std::env::var_os(COVEN_CODE_ANTHROPIC_OAUTH_CLIENT_ID).as_deref(),
        )
    {
        bail!(anthropic_oauth_client_id_required_message());
    }

    run_engine_passthrough(Some("auth"), args)
}

fn auth_login_requested(args: &[OsString]) -> bool {
    matches!(args.first().and_then(|arg| arg.to_str()), Some("login"))
}

fn auth_help_requested(args: &[OsString]) -> bool {
    args.iter()
        .any(|arg| matches!(arg.to_str(), Some("--help") | Some("-h")))
}

fn configured_oauth_client_id(client_id: Option<&OsStr>) -> bool {
    client_id
        .and_then(OsStr::to_str)
        .is_some_and(|client_id| !client_id.trim().is_empty())
}

fn anthropic_oauth_client_id_required_message() -> String {
    format!(
        "Coven Code's Anthropic OAuth login is not configured for this installation.\n\n\
`coven auth login` requires a registered Coven Code OAuth client ID in \
{COVEN_CODE_ANTHROPIC_OAUTH_CLIENT_ID}. Do not set an arbitrary client ID.\n\n\
Use one of these supported paths instead:\n\
  - Anthropic API: set ANTHROPIC_API_KEY, then start Coven Code.\n\
  - Claude Code: install and authenticate `claude`, then run `coven run claude <prompt>`.\n\
  - ChatGPT/Codex: run `coven code codex login`.\n\n\
If you operate a registered Coven Code OAuth client, set \
COVEN_CODE_ANTHROPIC_OAUTH_CLIENT_ID and run `coven auth login` again."
    )
}

fn login_usage() -> &'static str {
    "Usage: coven auth login [--console] [--label <name>]\n\n\
Authenticate Coven Code through Anthropic OAuth. This requires a registered Coven Code OAuth \
client ID in COVEN_CODE_ANTHROPIC_OAUTH_CLIENT_ID.\n\n\
  --console       Use the Anthropic Console OAuth flow.\n\
  --label <name>  Give the authenticated account profile a name."
}

/// Exec `coven-code` in place of the current process. Returns only on failure;
/// on success the child takes over this PID and stdio.
fn try_delegate_to_coven_code(binary: &Path) -> Result<()> {
    // Refuse engines older than the minimum the contract requires.
    match engine::engine_version(binary) {
        Ok(version) if !engine::version_meets_minimum(version) => {
            return Err(anyhow!(engine::engine_too_old_message(
                binary,
                version,
                engine::MIN_ENGINE_VERSION
            )));
        }
        Ok(version) => {
            // parse_version_output already stripped any -rc/build suffix, so the
            // pinned string parses cleanly for a tuple comparison here.
            if let Some(pinned) = engine::parse_version_output(engine::pinned_version()) {
                if version < pinned {
                    eprintln!(
                        "coven: warning — engine {}.{}.{} is older than the pinned {}; run `coven engine install` to update",
                        version.0, version.1, version.2, engine::pinned_version()
                    );
                } else if version > pinned {
                    eprintln!(
                        "coven: note — engine {}.{}.{} is newer than this build's pinned {}",
                        version.0,
                        version.1,
                        version.2,
                        engine::pinned_version()
                    );
                }
            }
        }
        // If we can't read the version, don't block launch — proceed and let the
        // engine speak for itself.
        Err(_) => {}
    }

    let mut command = engine_command(binary);
    // Pass through every flag the user supplied to `coven`/`coven tui` so
    // any future coven-code substrate flags work end-to-end. We strip argv[0]
    // and the optional leading `tui` subcommand because coven-code expects
    // its own argv layout.
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if matches!(
        args.first().and_then(|a| a.to_str()),
        Some("tui") | Some("chat")
    ) {
        args.remove(0);
    }
    command.args(args);
    exec_engine(command)
}

fn interactive_shell_route(
    stdin_is_terminal: bool,
    stdout_is_terminal: bool,
) -> InteractiveShellRoute {
    if stdin_is_terminal && stdout_is_terminal {
        InteractiveShellRoute::Chat
    } else {
        InteractiveShellRoute::PlainCast
    }
}

/// Exits 1 when a blocking problem is found (stale daemon, broken registered
/// repo, no harness available, missing coven-code) so scripts can gate on
/// `coven doctor && …`. Individual missing harnesses print advisory `[--]`
/// rows; when none is available, one aggregate `[!!]` row marks the blocking
/// failure. One working harness makes coven usable.
/// Everything `coven doctor` inspects, gathered before rendering so the
/// prose and `--json` surfaces read the same probe results and cannot drift.
struct DoctorReport {
    mobile_relay_connection: Option<mobile_memory::transport::connection::ConnectionStatus>,
    mobile_direct_connection: Option<mobile_memory::transport::connection::ConnectionStatus>,
    home: PathBuf,
    store: store::diagnostics::StoreReadability,
    project_root: Option<PathBuf>,
    daemon: Option<daemon::DaemonStatusState>,
    repos: Vec<DoctorRepoReport>,
    harnesses: Vec<harness::HarnessSummary>,
    engine: Option<DoctorEngineReport>,
    /// See [`credentials_lines`] for the meaning of the nesting.
    engine_auth: Option<Option<bool>>,
    familiars_manifest: PathBuf,
    familiars: std::result::Result<Vec<cockpit_sources::FamiliarDto>, String>,
    /// `COVEN_HOME/orders.toml`, the familiar orders registry.
    orders_registry: PathBuf,
    orders: familiar_orders::OrdersStatus,
    default_harness: Option<String>,
}

struct DoctorRepoReport {
    name: String,
    path: PathBuf,
    config_path: PathBuf,
    ok: bool,
}

struct DoctorEngineReport {
    path: PathBuf,
    source_label: String,
    version: Option<(u64, u64, u64)>,
    /// A `coven-code` that PATH resolves first but that is not the engine
    /// `coven` runs (the managed install wins the resolution order). Left as
    /// is, `coven-code --version` in a shell describes a different binary than
    /// `coven --version` reports, which reads as a broken upgrade.
    other_on_path: Option<PathBuf>,
}

impl DoctorReport {
    /// A blocking problem exists exactly when one of these holds; prose exit
    /// codes and the JSON `ok` field both derive from this list.
    /// `(length, limit)` when no daemon runs and none could: the home's
    /// socket path is too long to bind (coven#1345).
    fn daemon_socket_overflow(&self) -> Option<(usize, usize)> {
        if self.daemon.is_some() {
            return None;
        }
        let home = self
            .home
            .canonicalize()
            .unwrap_or_else(|_| self.home.clone());
        daemon::socket_path_overflow(&home)
    }

    fn healthy(&self) -> bool {
        let store_ok = !self.store.is_blocking();
        let daemon_ok = !matches!(self.daemon, Some(daemon::DaemonStatusState::Stale(_)))
            && self.daemon_socket_overflow().is_none();
        let repos_ok = self.repos.iter().all(|repo| repo.ok);
        let harness_ok = self.harnesses.iter().any(|harness| harness.available);
        let engine_ok = match &self.engine {
            None => false,
            Some(engine) => engine
                .version
                .map(engine::version_meets_minimum)
                .unwrap_or(true),
        };
        // An absent registry only warns: orders are not enforced until the
        // canon is installed. An installed registry that the store breaks fails.
        let orders_ok = !matches!(self.orders, familiar_orders::OrdersStatus::Invalid(_));
        store_ok && daemon_ok && repos_ok && harness_ok && engine_ok && orders_ok
    }
}

fn doctor_repo_config_path(
    name: &str,
    legacy_path: &Path,
    settings_path: Option<&Path>,
    loaded_settings: Option<&settings::Settings>,
) -> PathBuf {
    if loaded_settings.is_some_and(|value| value.coven_cli.repos.contains_key(name)) {
        settings_path.unwrap_or(legacy_path).to_path_buf()
    } else {
        legacy_path.to_path_buf()
    }
}

const ENGINE_VERSION_RECOVERY_HINT: &str =
    "check COVEN_ENGINE_BIN and PATH, or repair the managed engine with: coven engine install";

fn gather_doctor_report() -> Result<DoctorReport> {
    // Leave headroom for rendering within Cave's six-second execution limit.
    let probe_deadline = std::time::Instant::now() + engine::PROBE_TIMEOUT;
    let home = coven_home_dir()?;
    let store = store::diagnostics::inspect_store_readability(&home);
    let project_root = std::env::current_dir()
        .ok()
        .and_then(|cwd| project::canonical_project_root(&cwd).ok());
    let daemon = daemon::background_server_status(&home)?;
    let mobile_relay_connection = match &daemon {
        Some(daemon::DaemonStatusState::Running(_)) => {
            mobile_memory::relay_connection_for_doctor(&home)
        }
        Some(daemon::DaemonStatusState::Stale(_)) => None,
        None => Some(mobile_memory::transport::connection::ConnectionStatus {
            state: mobile_memory::transport::connection::ConnectionState::Offline,
            transport: mobile_memory::transport::connection::Transport::Relay,
        }),
    };
    let mobile_direct_connection = match &daemon {
        Some(daemon::DaemonStatusState::Running(_)) => {
            mobile_memory::direct_connection_for_doctor(&home)
        }
        Some(daemon::DaemonStatusState::Stale(_)) => None,
        None => Some(mobile_memory::transport::connection::ConnectionStatus {
            state: mobile_memory::transport::connection::ConnectionState::Offline,
            transport: mobile_memory::transport::connection::Transport::Direct,
        }),
    };
    let legacy_repos_config_path = repos_config::config_path(&home);
    let settings_config_path = settings::user_settings_path();
    let repos_config = repos_config::load_with_settings(&home, settings::cached())?;
    let repos = repos_config
        .entries()
        .map(|(name, path)| {
            let ok = path.is_dir() && path.join(".git").exists();
            let config_path = doctor_repo_config_path(
                name,
                &legacy_repos_config_path,
                settings_config_path.as_deref(),
                settings::cached(),
            );
            DoctorRepoReport {
                name: name.to_string(),
                path,
                config_path,
                ok,
            }
        })
        .collect();
    let harnesses = harness::configured_harnesses()?;
    let (engine, engine_auth) = match engine::resolve() {
        Some(resolved) => {
            let version = engine::engine_version_until(&resolved.path, probe_deadline).ok();
            let auth = engine_auth_summary(&resolved.path, probe_deadline);
            (
                Some(DoctorEngineReport {
                    source_label: engine_source_label(&resolved.source).to_string(),
                    version,
                    other_on_path: engine_other_on_path(&resolved),
                    path: resolved.path,
                }),
                Some(auth),
            )
        }
        None => (None, None),
    };
    let familiars = cockpit_sources::read_familiars(&home).map_err(|err| format!("{err:#}"));
    let orders = familiar_orders::check(&home);
    Ok(DoctorReport {
        mobile_relay_connection,
        mobile_direct_connection,
        familiars_manifest: home.join("familiars.toml"),
        orders_registry: familiar_orders::registry_path(&home),
        orders,
        home,
        store,
        project_root,
        daemon,
        repos,
        harnesses,
        engine,
        engine_auth,
        familiars,
        default_harness: default_harness_id(),
    })
}

fn run_doctor(json: bool) -> Result<()> {
    let report = gather_doctor_report()?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&doctor_json_body(&report))?
        );
        if !report.healthy() {
            exit_checks_failed();
        }
        return Ok(());
    }
    print_doctor_prose(&report);
    if !report.healthy() {
        println!("\nDoctor found problems; review the failing checks above.");
        exit_checks_failed();
    }
    Ok(())
}

/// Keep Doctor's line-oriented prose safe even when a user-controlled config
/// value contains terminal controls. Static line breaks are emitted by
/// `println!`; embedded control characters are rendered visibly instead of
/// being passed through to the terminal.
fn doctor_prose_line(value: impl AsRef<str>) -> String {
    let mut output = String::with_capacity(value.as_ref().len());
    for character in value.as_ref().chars() {
        if character.is_control() {
            use std::fmt::Write as _;
            write!(&mut output, "\\u{{{:x}}}", character as u32)
                .expect("writing to a String cannot fail");
        } else {
            output.push(character);
        }
    }
    output
}

fn print_doctor_line(value: impl AsRef<str>) {
    println!("{}", doctor_prose_line(value));
}

fn print_doctor_prose(report: &DoctorReport) {
    println!("Coven doctor");
    // Surfaced before anything else: if a shadowed install is answering, every
    // line below describes a different binary than the operator believes they
    // are running. Prose keeps the concrete paths -- the operator needs to know
    // which file to remove -- unlike the JSON report, which redacts them.
    let installations = install_conflict::current_installations("coven");
    let current_exe = std::env::current_exe().ok();
    let running = install_conflict::running_index(
        &installations,
        current_exe.as_deref(),
        &install_conflict::canonical,
    );
    // Asking npm costs a process spawn, so only do it when there is a conflict
    // to explain: the question "which copy will `npm install -g` overwrite?"
    // is what turns a list of paths into a diagnosis.
    let npm_prefix = if installations.len() > 1
        && installations.iter().any(|installation| {
            matches!(
                installation.origin,
                install_conflict::InstallOrigin::Npm { .. }
            )
        }) {
        npm_global_prefix()
    } else {
        None
    };
    let npm_writes_to = npm_prefix.as_deref().map(|prefix| {
        (
            prefix,
            install_conflict::index_for_npm_prefix(
                &installations,
                prefix,
                install_conflict::Platform::current(),
                &install_conflict::canonical,
            ),
        )
    });
    if installations.len() > 1 {
        println!();
    }
    for line in install_conflict::doctor_lines(
        &installations,
        running,
        current_exe.as_deref(),
        npm_writes_to,
        install_conflict::Platform::current(),
    ) {
        print_doctor_line(line);
    }
    print_doctor_line(format!("Store: {}", report.home.display()));
    print_doctor_line(format!(
        "  [{}] {}",
        report.store.prose_marker(),
        report.store.doctor_message()
    ));
    if let Some(hint) = report.store.doctor_hint() {
        print_doctor_line(format!("       {hint}"));
    }
    match &report.project_root {
        Some(root) => print_doctor_line(format!("Project: {}", root.display())),
        None => println!("Project: not inside a git/project root yet"),
    }

    println!("\nDaemon:");
    match &report.daemon {
        Some(daemon::DaemonStatusState::Running(status)) => {
            print_doctor_line(format!(
                "  [OK] Running (pid {}, socket {})",
                status.pid, status.socket
            ));
        }
        Some(daemon::DaemonStatusState::Stale(status)) => {
            print_doctor_line(format!(
                "  [!!] Stale (pid {}, socket {}) — run: coven daemon restart",
                status.pid, status.socket
            ));
        }
        None => match report.daemon_socket_overflow() {
            Some((length, limit)) => println!(
                "  [!!] Not running, and its socket path is {length} bytes; Unix sockets here allow at most {limit} — set COVEN_HOME to a shorter directory"
            ),
            None if report.store.is_blocking() => println!(
                "  [--] Not running — resolve the SQLite store error above before starting the daemon"
            ),
            None => println!("  [--] Not running — run: coven daemon start"),
        },
    }

    for (label, observation) in [
        ("relay", report.mobile_relay_connection),
        ("direct", report.mobile_direct_connection),
    ] {
        let state = observation
            .map(|observed| match observed.state {
                mobile_memory::transport::connection::ConnectionState::Offline => "offline",
                mobile_memory::transport::connection::ConnectionState::Connecting => "connecting",
                mobile_memory::transport::connection::ConnectionState::Authenticating => {
                    "authenticating"
                }
                mobile_memory::transport::connection::ConnectionState::Online => "online",
            })
            .unwrap_or("unavailable");
        print_doctor_line(format!("Mobile {label} connection: {state}"));
    }

    if !report.repos.is_empty() {
        println!("\nRepos:");
        for repo in &report.repos {
            let marker = if repo.ok { "OK" } else { "!!" };
            print_doctor_line(format!(
                "  [{marker}] {:<16} {}",
                repo.name,
                repo.path.display()
            ));
            if !repo.ok {
                print_doctor_line(format!(
                    "       fix the path in {}",
                    repo.config_path.display()
                ));
            }
        }
    }

    println!("\nHarnesses:");
    for harness in &report.harnesses {
        // Individual missing harnesses are advisory. The aggregate condition
        // below is the blocking failure when every supported harness is absent.
        let marker = if harness.available { "OK" } else { "--" };
        let availability = if harness.available {
            "executable is available"
        } else {
            "is missing"
        };
        print_doctor_line(format!(
            "  [{marker}] {:<18} `{}` {availability} ({})",
            harness.label,
            harness.executable,
            adapter_source_label(&harness.source)
        ));
        if !harness.available {
            print_doctor_line(format!("       {}", harness.install_hint));
        }
    }
    if !report.harnesses.iter().any(|harness| harness.available) {
        println!("  [!!] No supported harness is available");
    }

    println!("\nEngine:");
    match &report.engine {
        Some(engine) => {
            print_doctor_line(format!(
                "  [OK] {} ({})",
                engine.path.display(),
                engine.source_label
            ));
            if let Some(shadow) = &engine.other_on_path {
                print_doctor_line(format!(
                    "  [--] a different coven-code is first on PATH: {} — `coven-code` in this shell is not the engine `coven` runs; update the managed engine with: coven code update",
                    shadow.display()
                ));
            }
            match engine.version {
                Some(version) => {
                    let (a, b, c) = version;
                    let (min_a, min_b, min_c) = engine::MIN_ENGINE_VERSION;
                    if engine::version_meets_minimum(version) {
                        println!("       version {a}.{b}.{c} (minimum {min_a}.{min_b}.{min_c})");
                    } else {
                        println!(
                            "  [!!] version {a}.{b}.{c} is older than the minimum {min_a}.{min_b}.{min_c} — run: coven engine install"
                        );
                    }
                }
                None => {
                    println!("  [--] version: unknown (could not run the engine)");
                    println!("       {ENGINE_VERSION_RECOVERY_HINT}");
                }
            }
            println!("       pin: {}", engine::pinned_version());
        }
        None => {
            println!("  [!!] the Coven engine is missing — `coven` and `coven chat` need it");
            for line in coven_code_install_instructions(target_shell()).lines() {
                println!("     {line}");
            }
        }
    }

    print_familiars_section(&report.familiars_manifest, &report.familiars);
    print_orders_section(report);

    println!("\nCredentials:");
    for line in credentials_lines(report.engine_auth, &report.harnesses) {
        print_doctor_line(line);
    }

    println!("\nNext steps:");
    match report.default_harness.as_deref() {
        Some(harness) => {
            if report.engine.is_none() && matches!(harness, "codex" | "claude" | "copilot") {
                println!("  You can run {harness} directly without the Coven engine.");
            }
            println!("  Check your provider sign-in first. Running a prompt may incur charges.");
            println!("  Run the example from a project you want the harness to inspect.");
        }
        None => {
            println!("  Choose one harness and install it using the instructions above.");
            println!("  Run only its setup command. Your provider handles sign-in.");
        }
    }
    for line in doctor_next_steps(report.default_harness.as_deref()) {
        print_doctor_line(format!("  {line}"));
    }
}

/// The "Next steps" block, shared verbatim by the prose and `--json` outputs.
fn doctor_next_steps(default_harness: Option<&str>) -> Vec<String> {
    match default_harness {
        Some(default) => vec![
            format!("coven run {default} \"explain this repo in 5 bullets\""),
            "coven sessions".to_string(),
        ],
        None => vec![
            "Set up at least one harness in this same shell.".to_string(),
            "Codex: coven setup codex".to_string(),
            "Claude Code: coven setup claude".to_string(),
            "GitHub Copilot CLI: coven setup copilot".to_string(),
            "If PATH changed, open a new terminal and run `coven doctor` again.".to_string(),
            "Then run: coven daemon start".to_string(),
            "Install docs: https://docs.opencoven.ai/docs/guide/install".to_string(),
        ],
    }
}

#[derive(serde::Serialize)]
struct DoctorCheck {
    id: String,
    /// "pass", "warn", or "fail". Every "fail" is blocking (doctor exits 1);
    /// "warn" needs attention but does not block.
    status: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
}

impl DoctorCheck {
    fn pass(id: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            status: "pass",
            message: message.into(),
            hint: None,
        }
    }

    fn warn(id: impl Into<String>, message: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            id: id.into(),
            status: "warn",
            message: message.into(),
            hint,
        }
    }

    fn fail(id: impl Into<String>, message: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            id: id.into(),
            status: "fail",
            message: message.into(),
            hint,
        }
    }
}

/// Replace paths in the machine-readable doctor report with stable role
/// tokens. Doctor JSON is commonly attached to CI logs and bug reports; raw
/// absolute paths make otherwise identical reports host-specific and can leak
/// account or project directory names. The prose report intentionally keeps
/// the concrete paths for local troubleshooting.
struct DoctorJsonPathRedactor {
    role_replacements: Vec<(String, String)>,
    replacements: Vec<(String, String)>,
}

impl DoctorJsonPathRedactor {
    fn new(report: &DoctorReport) -> Self {
        let mut role_replacements = Vec::new();
        let mut replacements = Vec::new();
        let mut add_path = |path: &Path, token: String| {
            let rendered = path.display().to_string();
            role_replacements.push((rendered.clone(), token.clone()));

            // Only redact rooted paths with a normal component below the root.
            // Checking components rather than their count rejects Unix `/`,
            // Windows drive roots, and UNC share roots; prefix/root components
            // alone would otherwise create an unsafe broad substring
            // replacement. Root-relative Windows paths are still safe because
            // the normal component keeps the replacement narrow.
            if path.has_root()
                && path
                    .components()
                    .any(|component| matches!(component, std::path::Component::Normal(_)))
            {
                replacements.push((rendered, token));
            }
        };

        add_path(
            &report.familiars_manifest,
            "<familiars-manifest>".to_string(),
        );
        add_path(&report.orders_registry, "<orders-registry>".to_string());
        if let Some(engine) = &report.engine {
            add_path(&engine.path, "<engine>".to_string());
        }
        for repo in &report.repos {
            // A path may be registered under multiple aliases. Keep the token
            // path-scoped and neutral so insertion order cannot assign one
            // alias's identity to another alias's check.
            add_path(&repo.path, "<repo>".to_string());
            add_path(&repo.config_path, "<repos-config>".to_string());
        }
        if let Some(project_root) = &report.project_root {
            add_path(project_root, "<project>".to_string());
        }
        add_path(&report.home, "<coven-home>".to_string());

        if let Some(status) = report.daemon.as_ref().map(|state| match state {
            daemon::DaemonStatusState::Running(status)
            | daemon::DaemonStatusState::Stale(status) => status,
        }) {
            let socket = Path::new(&status.socket);
            add_path(socket, "<daemon-socket>".to_string());
        }

        // Replace children before parents, for example the manifest before
        // COVEN_HOME. `sort_by` is stable, so equally long exact paths retain
        // the role-specific insertion order above.
        replacements.sort_by_key(|entry| std::cmp::Reverse(entry.0.len()));
        Self {
            role_replacements,
            replacements,
        }
    }

    fn text(&self, value: impl AsRef<str>) -> String {
        self.replacements
            .iter()
            .fold(value.as_ref().to_string(), |redacted, (path, token)| {
                redacted.replace(path, token)
            })
    }

    /// Render a value that is itself a known path role. Exact roles can always
    /// become their semantic token, including relative paths and filesystem
    /// roots; unlike `text`, this never performs a broad substring replacement
    /// with those otherwise unsafe values.
    fn role_path(&self, value: &Path, token: &str) -> String {
        let rendered = value.display().to_string();
        self.role_replacements
            .iter()
            .find(|(path, registered_token)| {
                path == &rendered && registered_token.as_str() == token
            })
            .map_or_else(|| self.text(rendered), |(_, token)| token.clone())
    }
}

/// Derive the machine-readable check list from a gathered report. Statuses
/// mirror the prose markers: `fail` is exactly the set of conditions that
/// flip [`DoctorReport::healthy`], so `ok`/exit-code semantics stay identical
/// across both output modes.
fn doctor_checks(report: &DoctorReport) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();
    let paths = DoctorJsonPathRedactor::new(report);

    // Shadowed installs answer every command silently, so an upgrade appears to
    // do nothing and the operator concludes Coven is broken. Warn rather than
    // fail: several installs is legitimate on a developer machine, it just has
    // to be visible. Paths stay concrete here because the whole point is to
    // tell the operator which file to remove.
    let installations = install_conflict::current_installations("coven");
    if installations.len() > 1 {
        // Deliberately path-free. Doctor JSON is routinely attached to bug
        // reports and CI logs, and DoctorJsonPathRedactor exists to keep user
        // and project directory names out of it. The concrete paths an operator
        // needs -- and the removal command for each copy -- are printed by the
        // prose report instead. Origin kinds carry no paths and say at a glance
        // whether this is the npm-prefix trap or a stray cargo build.
        let shadowed = installations[1..]
            .iter()
            .map(|installation| install_conflict::origin_kind(&installation.origin))
            .collect::<Vec<_>>()
            .join(", ");
        checks.push(DoctorCheck::warn(
            "install:conflicts",
            format!(
                "{} coven executables on PATH (active: {}; shadowed: {shadowed})",
                installations.len(),
                install_conflict::origin_kind(&installations[0].origin)
            ),
            Some(
                "run `coven doctor` for the paths and the removal command for each copy; the first entry wins, so keep one install per machine"
                    .to_string(),
            ),
        ));
    } else {
        checks.push(DoctorCheck::pass(
            "install:conflicts",
            match installations.len() {
                0 => "coven is not on PATH (running from an explicit path)".to_string(),
                _ => "one coven on PATH".to_string(),
            },
        ));
    }

    checks.push(DoctorCheck {
        id: "store".to_string(),
        status: report.store.doctor_status(),
        message: report.store.doctor_message().to_string(),
        hint: report.store.doctor_hint().map(str::to_string),
    });

    checks.push(match &report.daemon {
        Some(daemon::DaemonStatusState::Running(status)) => DoctorCheck::pass(
            "daemon",
            format!(
                "running (pid {}, socket {})",
                status.pid,
                paths.role_path(Path::new(&status.socket), "<daemon-socket>")
            ),
        ),
        Some(daemon::DaemonStatusState::Stale(status)) => DoctorCheck::fail(
            "daemon",
            format!(
                "stale daemon record (pid {}, socket {})",
                status.pid,
                paths.role_path(Path::new(&status.socket), "<daemon-socket>")
            ),
            Some("run: coven daemon restart".to_string()),
        ),
        // A home whose socket cannot be bound would fail `daemon start` too,
        // so name that instead of suggesting it (coven#1345).
        None => match report.daemon_socket_overflow() {
            Some((length, limit)) => DoctorCheck::fail(
                "daemon",
                format!(
                    "not running, and its socket path is {length} bytes; Unix sockets here allow at most {limit}"
                ),
                Some("set COVEN_HOME to a shorter directory".to_string()),
            ),
            None if report.store.is_blocking() => DoctorCheck::warn(
                "daemon",
                "not running",
                Some("resolve the SQLite store error before starting the daemon".to_string()),
            ),
            None => DoctorCheck::warn(
                "daemon",
                "not running",
                Some("run: coven daemon start".to_string()),
            ),
        },
    });

    for repo in &report.repos {
        checks.push(if repo.ok {
            DoctorCheck::pass(
                format!("repo:{}", repo.name),
                paths.role_path(&repo.path, "<repo>"),
            )
        } else {
            DoctorCheck::fail(
                format!("repo:{}", repo.name),
                format!(
                    "{} is missing or not a git repository",
                    paths.role_path(&repo.path, "<repo>")
                ),
                Some(format!(
                    "fix the path in {}",
                    paths.role_path(&repo.config_path, "<repos-config>")
                )),
            )
        });
    }

    for harness in &report.harnesses {
        checks.push(if harness.available {
            DoctorCheck::pass(
                format!("harness:{}", harness.id),
                format!(
                    "`{}` executable is available ({})",
                    harness.executable, harness.source
                ),
            )
        } else {
            DoctorCheck::warn(
                format!("harness:{}", harness.id),
                format!("`{}` is missing", harness.executable),
                Some(harness.install_hint.trim().to_string()),
            )
        });
    }
    let available = report
        .harnesses
        .iter()
        .filter(|harness| harness.available)
        .count();
    checks.push(if available > 0 {
        DoctorCheck::pass(
            "harnesses",
            format!(
                "{available} of {} configured harness executables available",
                report.harnesses.len()
            ),
        )
    } else {
        DoctorCheck::fail(
            "harnesses",
            "no harness is available",
            Some("install codex, claude, or copilot, then rerun coven doctor".to_string()),
        )
    });

    checks.push(match &report.engine {
        None => DoctorCheck::fail(
            "engine",
            "the Coven engine is missing — `coven` and `coven chat` need it",
            Some("run: coven engine install".to_string()),
        ),
        Some(engine) => {
            let located = format!(
                "{} ({})",
                paths.role_path(&engine.path, "<engine>"),
                engine.source_label
            );
            match engine.version {
                None => DoctorCheck::warn(
                    "engine",
                    format!("{located}, version unknown (could not run the engine)"),
                    Some(ENGINE_VERSION_RECOVERY_HINT.to_string()),
                ),
                Some(version) => {
                    let (a, b, c) = version;
                    let (min_a, min_b, min_c) = engine::MIN_ENGINE_VERSION;
                    if engine::version_meets_minimum(version) {
                        DoctorCheck::pass(
                            "engine",
                            format!("{located}, version {a}.{b}.{c} (pin {})", engine::pinned_version()),
                        )
                    } else {
                        DoctorCheck::fail(
                            "engine",
                            format!(
                                "version {a}.{b}.{c} is older than the minimum {min_a}.{min_b}.{min_c}"
                            ),
                            Some("run: coven engine install".to_string()),
                        )
                    }
                }
            }
        }
    });
    if report
        .engine
        .as_ref()
        .is_some_and(|engine| engine.other_on_path.is_some())
    {
        checks.push(DoctorCheck::warn(
            "engine:path",
            "a different coven-code is first on PATH; `coven-code` in this shell is not the engine coven runs",
            Some(
                "update the managed engine with: coven code update; inspect the selected path with: coven engine status"
                    .to_string(),
            ),
        ));
    }

    checks.push(match &report.familiars {
        Err(error) => DoctorCheck::warn(
            "familiars",
            format!(
                "could not read {}: {error}",
                paths.role_path(&report.familiars_manifest, "<familiars-manifest>"),
                error = paths.text(error)
            ),
            Some(format!(
                "fix access to or contents of {}, then rerun coven doctor",
                paths.role_path(&report.familiars_manifest, "<familiars-manifest>")
            )),
        ),
        Ok(familiars) if familiars.is_empty() => DoctorCheck::pass(
            "familiars",
            format!(
                "none configured ({})",
                paths.role_path(&report.familiars_manifest, "<familiars-manifest>")
            ),
        ),
        Ok(familiars) => DoctorCheck::pass("familiars", format!("{} configured", familiars.len())),
    });
    checks.push(orders_check(report, &paths));

    if let Some(auth) = report.engine_auth {
        checks.push(match auth {
            Some(true) => DoctorCheck::warn(
                "credentials:engine",
                "authentication configured; provider turn not verified",
                Some("run an explicitly authorized test turn to verify provider access".to_string()),
            ),
            Some(false) => DoctorCheck::warn(
                "credentials:engine",
                "authentication not configured",
                Some(
                    "set ANTHROPIC_API_KEY, authenticate Claude Code, or configure OAuth then run: coven auth login"
                        .to_string(),
                ),
            ),
            None => DoctorCheck::warn(
                "credentials:engine",
                "authentication status unavailable; provider turn not verified",
                None,
            ),
        });
    }

    for harness in report
        .harnesses
        .iter()
        .filter(|harness| harness.id != engine::ENGINE_HARNESS_ID)
    {
        checks.push(if harness.available {
            DoctorCheck::warn(
                format!("credentials:{}", harness.id),
                "executable available; authentication not verified",
                Some(format!(
                    "authenticate or inspect local setup with: {}; verify provider access with an explicitly authorized test turn",
                    auth_setup_hint_for_harness(&harness.id)
                )),
            )
        } else {
            DoctorCheck::warn(
                format!("credentials:{}", harness.id),
                "authentication not checked because the executable is missing",
                Some(harness.install_hint.trim().to_string()),
            )
        });
    }

    checks
}

/// True when the store has at least one familiar, or its roster cannot be read.
/// With no familiars there is nothing to order, so a missing registry passes.
fn doctor_has_familiars(report: &DoctorReport) -> bool {
    report
        .familiars
        .as_ref()
        .map_or(true, |familiars| !familiars.is_empty())
}

const ORDERS_NOT_INSTALLED_HINT: &str =
    "familiar orders are not enforced until the orders registry is installed";
const ORDERS_INVALID_HINT: &str =
    "fix the orders registry, familiars.toml or ROLE.md frontmatter; doctor reports only and changes nothing";

fn orders_check(report: &DoctorReport, paths: &DoctorJsonPathRedactor) -> DoctorCheck {
    let registry = paths.role_path(&report.orders_registry, "<orders-registry>");
    match &report.orders {
        familiar_orders::OrdersStatus::NotInstalled if doctor_has_familiars(report) => {
            DoctorCheck::warn(
                "orders",
                format!("not installed ({registry})"),
                Some(ORDERS_NOT_INSTALLED_HINT.to_string()),
            )
        }
        familiar_orders::OrdersStatus::NotInstalled => {
            DoctorCheck::pass("orders", format!("not installed ({registry})"))
        }
        familiar_orders::OrdersStatus::Valid(summary) => DoctorCheck::pass(
            "orders",
            format!(
                "{} orders, {} familiars, {} roles valid",
                summary.orders, summary.familiars, summary.roles
            ),
        ),
        familiar_orders::OrdersStatus::Invalid(errors) => DoctorCheck::fail(
            "orders",
            format!(
                "{} problem(s): {}",
                errors.len(),
                paths.text(errors.join("; "))
            ),
            Some(ORDERS_INVALID_HINT.to_string()),
        ),
    }
}

/// Familiar orders: registry state and every rule violation, one per line.
fn print_orders_section(report: &DoctorReport) {
    let registry = report.orders_registry.display();
    match &report.orders {
        familiar_orders::OrdersStatus::NotInstalled => {
            if !doctor_has_familiars(report) {
                return;
            }
            println!("\nOrders:");
            print_doctor_line(format!("  [--] not installed ({registry})"));
            print_doctor_line(format!("       {ORDERS_NOT_INSTALLED_HINT}"));
        }
        familiar_orders::OrdersStatus::Valid(summary) => {
            println!();
            print_doctor_line(format!("Orders ({registry}):"));
            print_doctor_line(format!(
                "  [OK] {} orders, {} familiars, {} roles valid",
                summary.orders, summary.familiars, summary.roles
            ));
            let members = summary
                .members
                .iter()
                .map(|(order, count)| format!("{order}={count}"))
                .collect::<Vec<_>>()
                .join(" ");
            print_doctor_line(format!("       {members}"));
        }
        familiar_orders::OrdersStatus::Invalid(errors) => {
            println!();
            print_doctor_line(format!("Orders ({registry}):"));
            print_doctor_line(format!("  [!!] {} problem(s):", errors.len()));
            for error in errors {
                print_doctor_line(format!("       - {error}"));
            }
            print_doctor_line(format!("       {ORDERS_INVALID_HINT}"));
        }
    }
}

fn doctor_json_body(report: &DoctorReport) -> serde_json::Value {
    let checks = doctor_checks(report);
    let ok = checks.iter().all(|check| check.status != "fail");
    debug_assert_eq!(
        ok,
        report.healthy(),
        "check statuses drifted from healthy()"
    );
    serde_json::json!({
        "ok": ok,
        "blocking": !ok,
        "store": "<coven-home>",
        "project": report.project_root.as_ref().map(|_| "<project>"),
        "mobileRelayConnection": report.mobile_relay_connection,
        "mobileDirectConnection": report.mobile_direct_connection,
        "checks": checks,
        "nextSteps": doctor_next_steps(report.default_harness.as_deref()),
    })
}

/// Human label for an adapter spec's `source` field. The raw value ("bundled")
/// reads as a contradiction next to a missing executable ("missing (bundled)").
fn adapter_source_label(source: &str) -> &str {
    if source == "bundled" {
        "built-in adapter"
    } else {
        source
    }
}

/// Surface the configured familiars so operators can confirm which identities
/// `coven run --familiar <id>` will resolve, and how fresh each one's memory is.
/// Identity is the product's spine, so doctor should make it as visible as the
/// daemon and harness state — without claiming anything the manifest doesn't say.
fn print_familiars_section(
    manifest: &Path,
    familiars: &std::result::Result<Vec<cockpit_sources::FamiliarDto>, String>,
) {
    let familiars = match familiars {
        Ok(familiars) => familiars,
        Err(err) => {
            println!("\nFamiliars:");
            print_doctor_line(format!(
                "  [--] could not read {}: {err}",
                manifest.display()
            ));
            print_doctor_line(format!(
                "       fix access to or contents of {}, then rerun coven doctor",
                manifest.display()
            ));
            return;
        }
    };

    if familiars.is_empty() {
        println!("\nFamiliars:");
        print_doctor_line(format!("  none configured ({})", manifest.display()));
        println!(
            "  Create one with `coven familiar create <name>`, then run with \
             `coven run <harness> --familiar <id> \"...\"`."
        );
        return;
    }

    println!();
    print_doctor_line(format!("Familiars ({}):", manifest.display()));
    let id_width = familiars
        .iter()
        .map(|familiar| familiar.id.len())
        .max()
        .unwrap_or(0);
    for familiar in familiars {
        let role = if familiar.role.is_empty() {
            String::new()
        } else {
            format!(" — {}", familiar.role)
        };
        print_doctor_line(format!(
            "  {:<id_width$} {}{}  (memory: {})",
            familiar.id, familiar.display_name, role, familiar.memory_freshness
        ));
    }
}

fn run_adapter_command(command: AdapterCommand) -> Result<()> {
    match command {
        AdapterCommand::List { json } => run_adapter_list(json),
        AdapterCommand::Doctor { adapter, json } => run_adapter_doctor(adapter.as_deref(), json),
        AdapterCommand::Install { adapter } => run_adapter_install(&adapter),
        AdapterCommand::Models { adapter, json } => run_adapter_models(&adapter, json),
    }
}

fn run_adapter_models(adapter: &str, json: bool) -> Result<()> {
    let Some((program, args)) = harness::models_command(adapter)? else {
        if harness::configured_harnesses()?
            .iter()
            .any(|harness| harness.id == adapter)
        {
            anyhow::bail!(
                "adapter `{adapter}` does not declare a model listing; pass a model id with \
                 `coven run {adapter} --model <id>`"
            );
        }
        anyhow::bail!("unknown adapter `{adapter}`; run `coven adapter list`");
    };
    let models = harness_models::list_models(&program, &args, harness_models::LIST_TIMEOUT)
        .with_context(|| format!("listing models for adapter `{adapter}`"))?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "harness": adapter,
                "models": models,
            }))?
        );
        return Ok(());
    }
    let width = models.iter().map(|model| model.id.len()).max().unwrap_or(0);
    for model in models {
        match model.label {
            Some(label) => println!("{:<width$}  {label}", model.id),
            None => println!("{}", model.id),
        }
    }
    Ok(())
}

fn run_adapter_list(json: bool) -> Result<()> {
    let harnesses = harness::configured_harnesses()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&harnesses)?);
        return Ok(());
    }

    println!("Coven adapters");
    for harness in harnesses {
        let availability = if harness.available {
            "ready"
        } else {
            "missing"
        };
        let manifest = harness
            .manifest_path
            .as_deref()
            .map(|path| format!(" from {path}"))
            .unwrap_or_default();
        println!(
            "  {:<18} {:<10} `{}` {}{}",
            harness.id,
            availability,
            harness.executable,
            adapter_source_label(&harness.source),
            manifest
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyLoginStatus {
    SignedIn,
    SignedOut,
    Unknown,
}

/// Probe `agy login --status` using exit code alone (`0` = signed in, `1` =
/// signed out). Never capture stdout or stderr so account details cannot reach
/// logs or doctor reports.
fn probe_agy_login_status(executable: &str, timeout: Duration) -> AgyLoginStatus {
    let program = harness::spawn_executable_for_platform(executable);
    let mut child = match std::process::Command::new(program)
        .args(["login", "--status"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return AgyLoginStatus::Unknown,
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(0) => AgyLoginStatus::SignedIn,
                    Some(1) => AgyLoginStatus::SignedOut,
                    _ => AgyLoginStatus::Unknown,
                };
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return AgyLoginStatus::Unknown;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return AgyLoginStatus::Unknown;
            }
        }
    }
}

fn run_adapter_doctor(adapter: Option<&str>, json: bool) -> Result<()> {
    let harnesses = harness::configured_harnesses()?;
    let filtered: Vec<_> = match adapter {
        Some(id) => harnesses
            .into_iter()
            .filter(|harness| harness.id == id)
            .collect(),
        None => harnesses,
    };

    if let Some(id) = adapter {
        if filtered.is_empty() {
            anyhow::bail!(
                "unknown adapter `{id}`; run `coven adapter list` to see configured adapters"
            );
        }
    }

    let statuses: Vec<_> = filtered
        .iter()
        .map(|harness| {
            let login = (harness.id == "agy" && harness.available)
                .then(|| probe_agy_login_status(&harness.executable, Duration::from_secs(5)));
            (harness, login)
        })
        .collect();

    let ok = statuses
        .iter()
        .all(|(harness, login)| harness.available && *login != Some(AgyLoginStatus::SignedOut));
    if json {
        let checks: Vec<DoctorCheck> = statuses
            .iter()
            .map(|(harness, login)| {
                if !harness.available {
                    DoctorCheck::fail(
                        format!("adapter:{}", harness.id),
                        format!("`{}` is missing", harness.executable),
                        Some(harness.install_hint.trim().to_string()),
                    )
                } else if *login == Some(AgyLoginStatus::SignedOut) {
                    DoctorCheck::fail(
                        format!("adapter:{}", harness.id),
                        format!("`{}` is installed but not signed in", harness.executable),
                        Some(
                            "Run `agy login` to sign in to Antigravity, then retry `coven adapter doctor agy`."
                                .to_string(),
                        ),
                    )
                } else {
                    DoctorCheck::pass(
                        format!("adapter:{}", harness.id),
                        format!("`{}` is ready", harness.executable),
                    )
                }
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": ok,
                "blocking": !ok,
                "checks": checks,
            }))?
        );
        if !ok {
            exit_checks_failed();
        }
        return Ok(());
    }

    println!("Coven adapter doctor");
    for (harness, login) in &statuses {
        let ready = harness.available && *login != Some(AgyLoginStatus::SignedOut);
        let marker = if ready { "OK" } else { "!!" };
        let status = if !harness.available {
            "missing"
        } else if *login == Some(AgyLoginStatus::SignedOut) {
            "not signed in"
        } else {
            "ready"
        };
        println!(
            "  [{marker}] {:<18} `{}` is {status}",
            harness.label, harness.executable
        );
        if let Some(path) = harness.manifest_path.as_deref() {
            println!("       manifest: {path}");
        }
        if !harness.available {
            println!("       {}", harness.install_hint);
        } else if *login == Some(AgyLoginStatus::SignedOut) {
            println!(
                "       Run `agy login` to sign in to Antigravity, then retry `coven adapter doctor agy`."
            );
        }
    }
    if !ok {
        println!("\nAdapter doctor found unavailable adapters; see the [!!] lines above.");
        exit_checks_failed();
    }
    Ok(())
}

fn run_adapter_install(adapter: &str) -> Result<()> {
    let manifest = harness::known_adapter_manifest(adapter).ok_or_else(|| {
        anyhow!(
            "unknown adapter recipe `{adapter}`. Known recipes: {}",
            harness::known_adapter_recipe_names().join(", ")
        )
    })?;
    let coven_home = coven_home_dir()?;
    if !coven_home.is_dir() {
        durable_fs::create_dir_all(&coven_home)?;
    }
    let adapter_dir = harness::trusted_adapter_dir(&coven_home);
    let manifest_path = harness::trusted_adapter_manifest_path(&coven_home, adapter);

    std::fs::create_dir_all(&adapter_dir).with_context(|| {
        format!(
            "failed to create trusted adapter directory {}",
            adapter_dir.display()
        )
    })?;
    let installed = harness::trusted_adapter_manifest_matches_recipe(&manifest_path, adapter);
    if installed {
        println!(
            "Adapter `{adapter}` is already installed at {}",
            manifest_path.display()
        );
    } else {
        if let Ok(metadata) = manifest_path.symlink_metadata() {
            let remove_result =
                if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() {
                    std::fs::remove_dir_all(&manifest_path)
                } else {
                    std::fs::remove_file(&manifest_path)
                };
            remove_result.with_context(|| {
                format!(
                    "failed to replace trusted adapter manifest {}",
                    manifest_path.display()
                )
            })?;
        }
        std::fs::write(&manifest_path, manifest).with_context(|| {
            format!(
                "failed to write trusted adapter manifest {}",
                manifest_path.display()
            )
        })?;
        println!(
            "Installed adapter `{adapter}` at {}",
            manifest_path.display()
        );
    }

    println!("Next steps:");
    println!("  coven adapter doctor {adapter}");
    // Grok's contract requires an explicit --permission (its headless mode
    // auto-cancels would-prompt tool calls when `--permission` is omitted,
    // so the usual omitted-means-full convention doesn't apply — see the
    // manifest notes in harness.rs and docs/harnesses/grok-build.md). Teach
    // the documented invocation instead of one the docs call unsupported.
    if adapter == "grok" {
        println!("  coven run grok --permission full \"what is in this project?\"");
    } else {
        println!("  coven run {adapter} \"what is in this project?\"");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_patch(
    name: Option<String>,
    issue: Vec<String>,
    repo: Option<PathBuf>,
    harness: Option<String>,
    verify: Option<String>,
    non_interactive: bool,
    dry_run: bool,
    keep_session: bool,
) -> Result<()> {
    let coven_home = coven_home_dir()?;
    let repos_config = repos_config::load_with_settings(&coven_home, settings::cached())?;
    let resolved_name = name
        .or_else(|| repos_config.default_name().map(str::to_string))
        .unwrap_or_else(|| openclaw_repo::OPENCLAW_REPO_NAME.to_string());

    let start_dir = std::env::current_dir().context("failed to read current directory")?;
    let mapped_repo = repos_config.resolve(&resolved_name);
    let stored_repo = stored_repository_path(&resolved_name)?;
    let detected_repo = openclaw_repo::detect_repo(
        &resolved_name,
        repo.as_deref(),
        mapped_repo.as_deref(),
        &start_dir,
        stored_repo.as_deref(),
    )?;
    let git_state = openclaw_repo::inspect_git_state(&detected_repo.root)?;
    let issue = match joined_optional_issue(issue)? {
        Some(issue) => issue,
        None if non_interactive => anyhow::bail!(
            "issue text is required with --non-interactive; pass it as arguments, e.g. `coven patch openclaw \"fix the failing test\" --non-interactive --harness codex`"
        ),
        None => {
            prompt_for_required_line(&format!("What is broken in {}? ", detected_repo.repo_name))?
        }
    };
    let harness_id = match harness {
        // The configured-harness set is the authority, exactly as it is for
        // `coven run`: an unknown id fails here with the data-driven message
        // that names every configured harness and installable recipe, and the
        // availability check stays at launch so `--dry-run` still plans
        // against a harness that is not installed yet.
        Some(harness) => patch::HarnessId::validated(
            session_launch::validate_harness(&harness, session_launch::HarnessCheck::Configured)?
                .id,
        ),
        None if non_interactive => anyhow::bail!(
            "--harness is required with --non-interactive; add `--harness <configured-harness-id>`"
        ),
        None => choose_default_harness()?,
    };
    let verification_profile = patch::VerificationProfile::parse(verify.as_deref())?;

    let request = patch::PatchRequest {
        repo: detected_repo,
        git_state,
        issue,
        harness_id,
        verification_profile,
        non_interactive,
        dry_run,
        keep_session,
    };

    println!("{}", patch::summarize_patch_plan(&request));
    if dry_run {
        println!("\nRepair brief:\n{}", patch::build_repair_brief(&request));
        return Ok(());
    }

    if request.git_state.is_dirty() && !request.non_interactive {
        println!("\nExisting changes were detected. Coven will not stash or overwrite them.");
        if !confirm_yes("Continue and ask the harness to preserve existing changes? [y/N] ")? {
            return Err(Cancelled("Cancelled. The harness was not launched.".to_string()).into());
        }
    }

    if !request.non_interactive && !confirm_yes("Launch the harness now? [y/N] ")? {
        return Err(Cancelled("Cancelled. The harness was not launched.".to_string()).into());
    }

    let session_id = launch_patch_session(&request)?;
    remember_repo_location(&request.repo)?;
    let verification_results =
        verification::run_verification(&request.repo.root, &request.verification_profile)?;
    let verification_lines = verification_results
        .into_iter()
        .map(|result| match result.status {
            verification::VerificationStatus::Passed => format!("{} passed", result.command),
            verification::VerificationStatus::Failed(code) => {
                format!("{} failed with exit code {}", result.command, code)
            }
        })
        .collect::<Vec<_>>();
    let changed_files = openclaw_repo::changed_files(&request.repo.root)?;
    let status = if verification_lines
        .iter()
        .any(|line| line.contains(" failed "))
    {
        "verification failed"
    } else if changed_files.is_empty() {
        "blocked"
    } else {
        "patched"
    };

    println!(
        "{}",
        patch::summarize_patch_report(&patch::PatchReport {
            status: status.to_string(),
            session_id,
            changed_files,
            verification: verification_lines,
        })
    );
    Ok(())
}

fn stored_repository_path(repository_id: &str) -> Result<Option<PathBuf>> {
    let Some(store_path) = coven_store_path_if_exists()? else {
        return Ok(None);
    };
    let Some(conn) = store::open_existing_store_read_only(&store_path)? else {
        return Ok(None);
    };
    if !store::repositories_table_exists(&conn)? {
        return Ok(None);
    }
    Ok(store::get_repository(&conn, repository_id)?.map(|repo| PathBuf::from(repo.path)))
}

fn remember_repo_location(repo: &openclaw_repo::RepoHandle) -> Result<()> {
    let store_path = coven_store_path()?;
    let conn = store::open_store(&store_path)?;
    let now = current_timestamp();
    let existing = store::get_repository(&conn, &repo.repo_name)?;
    store::upsert_repository(
        &conn,
        &store::RepositoryRecord {
            id: repo.repo_name.clone(),
            path: repo.root.to_string_lossy().into_owned(),
            package_name: repo.package_name.clone(),
            created_at: existing
                .map(|repo| repo.created_at)
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        },
    )
}

fn joined_optional_issue(issue: Vec<String>) -> Result<Option<String>> {
    if issue.is_empty() {
        return Ok(None);
    }
    let joined = issue.join(" ").trim().to_string();
    if joined.is_empty() {
        anyhow::bail!(
            "issue text must not be empty when provided; describe what is broken, e.g. `coven patch openclaw \"fix the failing gateway auth test\"`"
        );
    }
    Ok(Some(joined))
}

fn prompt_for_required_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush().context("failed to flush prompt")?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .context("failed to read input")?;
    let line = line.trim().to_string();
    if line.is_empty() {
        anyhow::bail!("a response is required; type a non-empty answer, or press Ctrl-C to cancel");
    }
    Ok(line)
}

fn prompt_for_optional_line(prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    io::stdout().flush().context("failed to flush prompt")?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .context("failed to read input")?;
    let line = line.trim().to_string();
    Ok((!line.is_empty()).then_some(line))
}

fn confirm_yes(prompt: &str) -> Result<bool> {
    print!("{prompt}");
    io::stdout().flush().context("failed to flush prompt")?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .context("failed to read input")?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes" | "YES" | "Yes"))
}

/// Bundled harnesses `coven patch` auto-selects from, in preference order.
/// Only the publicly supported set is auto-selected; a trusted adapter recipe
/// still runs a patch, but the operator has to name it with `--harness`.
const PATCH_DEFAULT_HARNESS_PREFERENCE: [&str; 3] = ["codex", "claude", "copilot"];

fn choose_default_harness() -> Result<patch::HarnessId> {
    let harnesses = harness::configured_harnesses()?;
    pick_patch_default_harness(&harnesses).ok_or_else(|| {
        anyhow::anyhow!(
            "no supported harness is available; install {}, then run `coven doctor` for setup guidance",
            PATCH_DEFAULT_HARNESS_PREFERENCE.join(", ")
        )
    })
}

fn pick_patch_default_harness(harnesses: &[harness::HarnessSummary]) -> Option<patch::HarnessId> {
    PATCH_DEFAULT_HARNESS_PREFERENCE.iter().find_map(|id| {
        harnesses
            .iter()
            .find(|harness| harness.id == *id && harness.available)
            .map(|harness| patch::HarnessId::validated(&harness.id))
    })
}

fn pick_default_harness(harnesses: &[harness::HarnessSummary]) -> Option<String> {
    for id in [engine::ENGINE_HARNESS_ID, "codex", "claude", "copilot"] {
        if let Some(h) = harnesses.iter().find(|h| h.id == id && h.available) {
            return Some(h.id.clone());
        }
    }
    None
}

fn default_harness_id() -> Option<String> {
    pick_default_harness(&harness::built_in_harnesses())
}

fn launch_patch_session(request: &patch::PatchRequest) -> Result<String> {
    let selected_harness = session_launch::validate_harness(
        request.harness_id.as_str(),
        session_launch::HarnessCheck::Available,
    )?;
    let maintenance_writer = acquire_session_writer(&request.repo.root, "patch-session")?;
    let coven_home = coven_home_dir()?;
    let store_path = coven_home.join(STORE_FILE_NAME);
    let conn = store::open_store(&store_path)?;
    let now = current_timestamp();
    let brief = patch::build_repair_brief(request);
    let record = session_launch::new_session_record(session_launch::NewSessionParams {
        id: Uuid::new_v4().to_string(),
        project_root: request.repo.root.to_string_lossy().into_owned(),
        harness: selected_harness.id.to_string(),
        title: session_title(Some(&format!("Patch {}", request.repo.repo_name)), &brief),
        status: DEFAULT_SESSION_STATUS.to_string(),
        now: now.clone(),
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: None,
    });
    let _session_owner = store::direct_owner::claim(&coven_home, &record.id)?;
    store::insert_session(&conn, &record)?;
    let metadata = serde_json::json!({
        "patchTarget": request.repo.repo_name,
        "repoRoot": request.repo.root,
        "issue": request.issue,
        "harnessId": request.harness_id.as_str(),
        "verificationProfile": request.verification_profile.as_str(),
        "status": "running"
    });
    store::insert_event_with_privacy(
        &conn,
        &coven_home,
        &store::EventRecord {
            seq: 0,
            id: Uuid::new_v4().to_string(),
            session_id: record.id.clone(),
            kind: "patch_metadata".to_string(),
            payload_json: metadata.to_string(),
            created_at: now,
        },
    )?;

    // Build the harness command before activation: it has no side effects, so
    // constructing it can't race with sacrifice deleting the row out from
    // under us. The harness itself is only spawned once the shared CAS helper
    // confirms this row is still `created` and flips it to `running`; if the
    // row was sacrificed or is otherwise non-`created`, the helper bails
    // before `run_harness_attached` ever runs.
    let launch_mode = harness_launch_mode_for_stdio(&selected_harness.id);
    let mut command = pty_runner::build_harness_command(
        &selected_harness.id,
        &brief,
        &request.repo.root,
        launch_mode,
    )?;
    apply_maintenance_participant(&mut command, maintenance_writer.as_ref())?;
    let result = activate_direct_launch_with_runner(&conn, &record.id, || {
        run_harness_attached(&command, launch_mode, false)
    })?;
    store::update_session_status(
        &conn,
        &record.id,
        result.status,
        result.exit_code,
        &current_timestamp(),
    )?;
    Ok(record.id)
}

/// Connects the harness's MCP stdio to the attempt's scoped read channel,
/// named by the environment the daemon's MCP configuration sets.
#[cfg(unix)]
fn run_scoped_read_relay() -> Result<()> {
    use automations::scoped_read::channel;
    let socket = std::env::var_os(channel::CHANNEL_ENV)
        .context("the scoped read relay runs only from the daemon's MCP configuration")?;
    let presented = std::env::var(channel::TOKEN_ENV)
        .context("the scoped read relay runs only from the daemon's MCP configuration")?;
    channel::relay(
        Path::new(&socket),
        &presented,
        io::stdin(),
        io::stdout().lock(),
    )
    .context("the scoped read channel closed")
}

#[cfg(not(unix))]
fn run_scoped_read_relay() -> Result<()> {
    anyhow::bail!("the scoped read service is not available on this platform")
}

fn run_api_key_command(command: ApiKeyCommand) -> Result<()> {
    use automations::scoped_read::credential;
    let home = paths::coven_home_dir()?;
    match command {
        ApiKeyCommand::Set => {
            if io::stdin().is_terminal() {
                anyhow::bail!("pipe the key on standard input; it is never read from the terminal, so it cannot be echoed");
            }
            let mut text = zeroize::Zeroizing::new(String::new());
            io::stdin()
                .lock()
                .take(4096)
                .read_to_string(&mut text)
                .context("reading the key from standard input")?;
            credential::store(&home, &text)?;
            println!("Saved the Anthropic API key for Runtime Authority runs.");
        }
        ApiKeyCommand::Status { json } => {
            let saved = credential::load(&home)?.is_some();
            if json {
                println!("{}", serde_json::json!({ "saved": saved }));
            } else if saved {
                println!("An Anthropic API key is saved for Runtime Authority runs.");
            } else {
                println!("No Anthropic API key is saved for Runtime Authority runs.");
            }
        }
        ApiKeyCommand::Remove => {
            if credential::remove(&home)? {
                println!("Removed the Anthropic API key.");
            } else {
                println!("No Anthropic API key was saved.");
            }
        }
    }
    Ok(())
}

fn run_automations_command(command: AutomationsCommand) -> Result<()> {
    use automations::operator_cli::{run, View};
    match command {
        AutomationsCommand::Doctor { json } => automations::doctor_cli::run(json),
        AutomationsCommand::Status { json } => run(View::Status, json),
        AutomationsCommand::Occurrence { id, json } => run(View::Occurrence(&id), json),
        AutomationsCommand::Run { id, json } => run(View::Run(&id), json),
        AutomationsCommand::Attempts { run_id, json } => run(View::Attempts(&run_id), json),
        AutomationsCommand::Explain {
            automation_id,
            json,
        } => run(View::Explain(&automation_id), json),
        AutomationsCommand::Schedule {
            from,
            to,
            automation,
            observed_at,
            limit,
            // Required by the parser; there is no other mode.
            dry_run: _,
            json,
        } => automations::schedule_cli::run(
            &automations::schedule_cli::Args {
                from: &from,
                to: &to,
                automation: automation.as_deref(),
                observed_at: observed_at.as_deref(),
                limit,
            },
            json,
        ),
        AutomationsCommand::Reconcile {
            run_id,
            dry_run,
            json,
        } => automations::operator_cli::reconcile(&run_id, dry_run, json),
        AutomationsCommand::Cancel {
            run_id,
            reason,
            json,
            ..
        } => automations::cancel_cli::run(run_id, reason, json),
        AutomationsCommand::Retry {
            run_id,
            prior_attempt,
            prior_disposition,
            note,
            json,
        } => automations::retry_cli::run(
            &run_id,
            prior_attempt,
            prior_disposition,
            note.as_deref(),
            json,
        ),
        AutomationsCommand::Leases {
            automation_id,
            limit,
            cursor,
            json,
        } => automations::lease_cli::run(automation_id.as_deref(), limit, cursor.as_deref(), json),
        AutomationsCommand::Events {
            stream,
            id,
            after,
            from,
            limit,
            json,
        } => automations::events_cli::run(
            &automations::events_cli::Query {
                stream,
                id: id.as_deref(),
                after,
                from: from.as_deref(),
                limit,
            },
            json,
        ),
        AutomationsCommand::ScopedReadRelay => run_scoped_read_relay(),
        AutomationsCommand::ApiKey { command } => run_api_key_command(command),
        AutomationsCommand::Conformance { command } => match command {
            AutomationsConformanceCommand::CommandCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::command_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::ResultDeliveryCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::result_delivery_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::RunSettlementCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::run_settlement_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::RunLaunchCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::run_launch_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::AttemptRetryCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::attempt_retry_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::OccurrenceRecoveryCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::occurrence_recovery_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::RunCancellationCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::run_cancellation_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::FlatCancellationCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::flat_cancellation_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::TimeoutEnforcementCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::timeout_enforcement_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::HeldSettlementCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::held_settlement_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::AutomaticRetryCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::automatic_retry_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::RetryTimeoutCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::retry_timeout_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::WaitingRetryCancellationCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::waiting_retry_cancellation_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::RunNowCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::run_now_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::RunNowEnvelopeCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::run_now_envelope_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::TickCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::tick_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::NoProcessReceiptCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::no_process_receipt_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::EventFeedCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::event_feed_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::CancellationTimeoutCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::cancellation_timeout_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::ScopedReadCrashWorker => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                automations::conformance_target::scoped_read_crash_worker(&request)
                    .map_err(|message| anyhow!(message))
            }
            AutomationsConformanceCommand::Capability => {
                println!(
                    "{}",
                    serde_json::to_string(&automations::conformance_target::capability())?
                );
                Ok(())
            }
            AutomationsConformanceCommand::Evaluate => {
                let payload = read_conformance_request(io::stdin().lock())?;
                let request = serde_json::from_str(&payload)
                    .map_err(|_| anyhow!("conformance request is invalid"))?;
                let response = automations::conformance_target::evaluate(&request)
                    .map_err(|message| anyhow!(message))?;
                println!("{}", serde_json::to_string(&response)?);
                Ok(())
            }
            AutomationsConformanceCommand::SchedulerLeadershipProbe { home, at } => {
                let response =
                    automations::conformance_target::scheduler_leadership_probe(&home, &at)
                        .map_err(|message| anyhow!(message))?;
                println!("{}", serde_json::to_string(&response)?);
                Ok(())
            }
        },
    }
}

const MAX_CONFORMANCE_REQUEST_BYTES: usize = 1024 * 1024;

fn read_conformance_request(reader: impl Read) -> Result<String> {
    let mut payload = Vec::new();
    reader
        .take((MAX_CONFORMANCE_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut payload)
        .map_err(|_| anyhow!("conformance request is invalid"))?;
    if payload.len() > MAX_CONFORMANCE_REQUEST_BYTES {
        bail!("conformance request is invalid");
    }
    String::from_utf8(payload).map_err(|_| anyhow!("conformance request is invalid"))
}

fn run_logs_command(command: LogsCommand) -> Result<()> {
    match command {
        LogsCommand::Prune {
            dry_run,
            raw_days,
            event_days,
        } => prune_logs_command(dry_run, raw_days, event_days),
    }
}

fn prune_logs_command(dry_run: bool, raw_days: Option<u64>, event_days: Option<u64>) -> Result<()> {
    let home = coven_home_dir()?;
    prune_logs_at_home(&home, dry_run, raw_days, event_days)
}

fn prune_logs_at_home(
    home: &Path,
    dry_run: bool,
    raw_days: Option<u64>,
    event_days: Option<u64>,
) -> Result<()> {
    let config = privacy::load_with_settings(home, settings::cached())
        .context("failed to load privacy configuration for log pruning")?;
    let raw_days = raw_days
        .unwrap_or(config.raw_artifact_retention_days)
        .max(1);
    let event_days = event_days.unwrap_or(config.log_retention_days).max(1);
    let now = current_timestamp();
    let raw_cutoff = store::retention_cutoff(&now, raw_days)?;
    let event_cutoff = store::retention_cutoff(&now, event_days)?;
    let conn = store::open_store(&home.join(STORE_FILE_NAME))?;
    let raw_count = store::count_prunable_sensitive_artifacts(&conn, &now, &raw_cutoff)?;
    let event_count = store::count_events_older_than(&conn, &event_cutoff)?;

    if dry_run {
        println!(
            "logs prune dryRun=true rawArtifacts={raw_count} events={event_count} rawDays={raw_days} eventDays={event_days}"
        );
        return Ok(());
    }

    let raw_pruned = store::prune_sensitive_artifacts(&conn, &now, &raw_cutoff)?;
    let events_pruned = store::prune_events_older_than(&conn, &event_cutoff)?;
    println!(
        "logs pruned rawArtifacts={raw_pruned} events={events_pruned} rawCutoff={raw_cutoff} eventCutoff={event_cutoff}"
    );
    Ok(())
}

fn run_executor_command(command: ExecutorCommand) -> Result<()> {
    match command {
        ExecutorCommand::Probe => {
            let home = coven_home_dir()?;
            let probe = executor_node::build_probe(&home)?;
            println!("{}", serde_json::to_string(&probe)?);
            Ok(())
        }
        ExecutorCommand::RunJob => {
            let payload =
                io::read_to_string(io::stdin()).context("failed to read job spec from stdin")?;
            let envelope = executor_node::run_job_from_stdin_payload(&payload);
            println!("{}", serde_json::to_string(&envelope)?);
            Ok(())
        }
    }
}

fn run_vacuum_command() -> Result<()> {
    let store_path = coven_store_path()?;
    let report = store::vacuum_store_path(&store_path)?;
    let integrity = if report.integrity_check.iter().any(|line| line != "ok") {
        report.integrity_check.join("; ")
    } else {
        "ok".to_string()
    };
    let index = if report.event_index_rebuilt {
        "event index rebuilt"
    } else {
        "no event index to rebuild"
    };
    println!(
        "Coven store: vacuumed ({index}, integrity {integrity}, path {})",
        store_path.display()
    );
    Ok(())
}

/// Pick the archive checksum for `coven engine install`. The built-in pin is
/// authoritative: `--sha256` only fills in when no pin exists, and a flag
/// that contradicts a pin is an error rather than an override.
fn resolve_install_sha256<'a>(
    pinned: Option<&'a str>,
    flag: Option<&'a str>,
    version: &str,
    artifact: &str,
) -> Result<&'a str> {
    match (pinned, flag) {
        (Some(pin), Some(flag)) if !pin.eq_ignore_ascii_case(flag) => bail!(
            "--sha256 contradicts the built-in pin for engine {version} ({artifact}): \
             pinned {pin}, got {flag}. Drop --sha256 to install the pinned archive."
        ),
        (Some(pin), _) => Ok(pin),
        (None, Some(flag)) => Ok(flag),
        (None, None) => bail!(
            "no pinned checksum for Coven engine {version} ({artifact}); \
             pass --sha256 <HEX> with the archive's expected checksum"
        ),
    }
}

fn run_engine_command(command: EngineCommand) -> Result<()> {
    match command {
        EngineCommand::Update(args) => engine_update::run(args),
        EngineCommand::Status { json } => engine_status(json),
        EngineCommand::Install {
            version,
            sha256,
            force,
        } => {
            let version = version.unwrap_or_else(|| engine::pinned_version().to_string());
            let version = engine_update::normalize_version(&version)?;
            let (os, arch) = engine_install::current_platform()?;
            let artifact = engine_install::artifact_name(os, arch);
            // The built-in pin is only valid for the pinned version (artifact
            // filenames are version-independent).
            let pinned = (version == engine::pinned_version())
                .then(|| engine::pinned_sha256(&artifact))
                .flatten();
            let expected_sha256 =
                resolve_install_sha256(pinned, sha256.as_deref(), version, &artifact)?;
            let (path, outcome) = engine_install::install(version, expected_sha256, force, true)?;
            match outcome {
                engine_install::InstallOutcome::Installed => {
                    println!("Installed Coven engine {version} at {}", path.display());
                }
                engine_install::InstallOutcome::AlreadyPresent => {
                    println!(
                        "Coven engine {version} already present at {} (use --force to reinstall)",
                        path.display()
                    );
                }
            }
            Ok(())
        }
        EngineCommand::Which => match engine::resolve() {
            Some(resolved) => {
                println!("{}", resolved.path.display());
                Ok(())
            }
            None => {
                std::process::exit(1);
            }
        },
    }
}

/// The first `coven-code` on PATH when it is not the engine `coven` resolved.
/// Compared by path even when resolution itself went through PATH: the
/// resolver tries a fixed `.exe`/`.cmd`/`.bat` order while the shell honours
/// PATHEXT, so the two can pick different shims from the same directory.
fn engine_other_on_path(resolved: &engine::ResolvedEngine) -> Option<PathBuf> {
    let first = install_conflict::current_installations("coven-code")
        .into_iter()
        .next()?;
    let same = match (
        install_conflict::canonical(&first.path),
        install_conflict::canonical(&resolved.path),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => first.path == resolved.path,
    };
    (!same).then_some(first.path)
}

/// `npm prefix -g`, bounded to a few seconds so a wedged npm never hangs
/// `coven doctor`. `None` when npm is absent, fails, or times out; doctor then
/// simply omits the line that names where `npm install -g` writes.
fn npm_global_prefix() -> Option<PathBuf> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::mpsc::{self, TryRecvError};
    use std::time::{Duration, Instant};

    const TIMEOUT: Duration = Duration::from_secs(5);
    const OUTPUT_LIMIT: usize = 64 * 1024;
    let deadline = Instant::now() + TIMEOUT;

    // Windows ships npm as a batch script; std spawns `.cmd` through cmd.exe
    // with its arguments escaped, and these arguments are constants anyway.
    let program = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let mut command = Command::new(program);
    command
        .args(["prefix", "-g"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, mut process_tree) =
        pty_runner::spawn_strict_child_process_tree(&mut command).ok()?;
    let stdout = child.stdout.take()?;
    let (sender, receiver) = mpsc::channel::<std::io::Result<Vec<u8>>>();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout
            .take((OUTPUT_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .map(|_| bytes);
        let _ = sender.send(result);
    });

    let mut output = None;
    let mut exited_ok = None;
    loop {
        if output.is_none() {
            match receiver.try_recv() {
                Ok(Ok(bytes)) if bytes.len() <= OUTPUT_LIMIT => output = Some(bytes),
                Ok(_) | Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => {}
            }
        }
        if exited_ok.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => exited_ok = Some(status.success()),
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if output.is_some() && exited_ok.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if exited_ok.is_none() {
        process_tree.terminate(&mut child);
        let _ = child.try_wait();
    }
    if exited_ok != Some(true) {
        return None;
    }
    let text = String::from_utf8(output?).ok()?;
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(PathBuf::from(line))
}

fn engine_source_label(source: &engine::EngineSource) -> &'static str {
    match source {
        engine::EngineSource::EnvOverride => "COVEN_ENGINE_BIN override",
        engine::EngineSource::Managed => "managed (~/.coven/engine)",
        engine::EngineSource::PathLookup => "PATH",
        engine::EngineSource::LegacyHome => "legacy (~/.coven-code/bin)",
    }
}

/// Query the engine's local auth state via `auth status --json` within Doctor's
/// shared deadline, so a hung engine cannot hold the report open. Returns `Some(configured)` only
/// when the JSON value agrees with the engine contract's exit status (0 for
/// configured, 1 for not configured). This is local configuration evidence,
/// not proof that a provider turn succeeds.
fn engine_auth_summary(binary: &Path, deadline: std::time::Instant) -> Option<bool> {
    let (status, bytes) =
        engine::probe_stdout(binary, &["auth", "status", "--json"], deadline, 1024 * 1024)?;
    parse_engine_auth_summary(status.code(), std::str::from_utf8(&bytes).ok()?)
}

/// Parse only the engine's boolean auth summary and reject contradictory
/// status/output pairs. Additional fields are deliberately ignored so Doctor
/// never forwards provider metadata or credential material.
fn parse_engine_auth_summary(exit_code: Option<i32>, stdout: &str) -> Option<bool> {
    let json: serde_json::Value = serde_json::from_str(stdout).ok()?;
    let configured = json.get("loggedIn")?.as_bool()?;
    match (exit_code, configured) {
        (Some(0), true) | (Some(1), false) => Some(configured),
        _ => None,
    }
}

/// Pure formatter for the "Credentials:" section of `coven doctor`.
///
/// `engine_auth` is:
/// - `None`          — engine binary is missing; skip engine auth row entirely
/// - `Some(None)`    — engine present but local auth status is unavailable
/// - `Some(Some(true))`  — engine reports local authentication configured
/// - `Some(Some(false))` — engine reports local authentication not configured
///
/// Harnesses with `id == "coven-code"` are skipped (that is the engine, shown above).
///
/// Returns lines ready to print (already prefixed with two-space indent).
fn credentials_lines(
    engine_auth: Option<Option<bool>>,
    harnesses: &[harness::HarnessSummary],
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();

    // --- Engine (Coven Code) ---
    match engine_auth {
        None => {
            lines
                .push("  [!!] Coven Code (engine) — missing; see Engine section above".to_string());
        }
        Some(Some(true)) => {
            lines.push(
                "  [--] Coven Code (engine) — authentication configured; provider turn not verified"
                    .to_string(),
            );
        }
        Some(Some(false)) => {
            lines.push(
                "  [--] Coven Code (engine) — authentication not configured; set ANTHROPIC_API_KEY, use Claude Code, or configure OAuth".to_string(),
            );
        }
        Some(None) => {
            lines.push(
                "  [--] Coven Code (engine) — authentication status unavailable; provider turn not verified"
                    .to_string(),
            );
        }
    }

    // --- Each configured harness (skip coven-code; it is the engine above) ---
    for h in harnesses {
        if h.id == "coven-code" {
            continue;
        }
        if h.available {
            let setup_hint = auth_setup_hint_for_harness(&h.id);
            lines.push(format!(
                "  [--] {} — executable available; authentication not verified; authenticate or inspect local setup with `{}`; verify provider access with an explicitly authorized test turn",
                h.label, setup_hint
            ));
        } else {
            lines.push(format!(
                "  [--] {} — not installed. See Harnesses above.",
                h.label
            ));
        }
    }

    lines
}

/// Return the canonical authentication or local-status command for a harness.
/// Running this command is not proof that a provider turn will succeed.
///
/// Every branch must return a command the user can actually paste: doctor
/// renders this inside backticks, so prose like "see harness docs" reads as a
/// command that does not exist. Harnesses outside the bundled set arrive
/// through an adapter manifest, and `coven adapter doctor <id>` is their
/// canonical local-status command — it reports readiness and prints the
/// adapter's own install/authentication hint.
fn auth_setup_hint_for_harness(harness_id: &str) -> String {
    match harness_id {
        "codex" => "coven setup codex".to_string(),
        "claude" => "coven setup claude".to_string(),
        "copilot" => "coven setup copilot".to_string(),
        other => format!("coven adapter doctor {other}"),
    }
}

fn engine_status(json: bool) -> Result<()> {
    match engine::resolve() {
        Some(resolved) => {
            let version = engine::engine_version(&resolved.path).ok();
            let version_str = version
                .map(|(a, b, c)| format!("{a}.{b}.{c}"))
                .unwrap_or_else(|| "unknown".to_string());
            if json {
                let obj = serde_json::json!({
                    "installed": true,
                    "path": resolved.path.display().to_string(),
                    "source": engine_source_label(&resolved.source),
                    "version": version_str,
                    "pin": engine::pinned_version(),
                });
                println!("{}", serde_json::to_string_pretty(&obj)?);
            } else {
                println!("Coven engine");
                println!("  Path:    {}", resolved.path.display());
                println!("  Source:  {}", engine_source_label(&resolved.source));
                println!("  Version: {version_str}");
                println!(
                    "  CLI pin: {} (used by `coven engine install`)",
                    engine::pinned_version()
                );
                println!("  Update:  coven code update (latest stable engine)");
            }
            Ok(())
        }
        None => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({"installed": false}))?
                );
            } else {
                println!("Coven engine: not installed");
                println!("  Run: coven engine install");
            }
            Ok(())
        }
    }
}

fn run_daemon_command(command: DaemonCommand) -> Result<()> {
    let home = coven_home_dir()?;
    match command {
        DaemonCommand::Start => {
            let current_exe =
                std::env::current_exe().context("failed to resolve current executable")?;
            let status =
                daemon::ensure_background_server(&home, &current_exe, current_timestamp())?;
            println!(
                "Coven daemon: running (pid {}, socket {})",
                status.pid, status.socket
            );
        }
        DaemonCommand::Restart => {
            let current_exe =
                std::env::current_exe().context("failed to resolve current executable")?;
            let (was_running, status) =
                daemon::restart_background_server(&home, &current_exe, current_timestamp())?;
            if was_running {
                println!(
                    "Coven daemon: restarted (pid {}, socket {})",
                    status.pid, status.socket
                );
            } else {
                println!(
                    "Coven daemon: running (pid {}, socket {})",
                    status.pid, status.socket
                );
            }
        }
        DaemonCommand::Status { json } => {
            let state = daemon::background_server_status(&home)?;
            if json {
                println!("{}", render_daemon_status_json(state.as_ref())?);
            } else {
                match &state {
                    Some(daemon::DaemonStatusState::Running(status)) => {
                        println!(
                            "Coven daemon: running (pid {}, socket {})",
                            status.pid, status.socket
                        );
                    }
                    Some(daemon::DaemonStatusState::Stale(status)) => println!(
                        "Coven daemon: stale (pid {}, socket {})",
                        status.pid, status.socket
                    ),
                    None => println!("Coven daemon: not running"),
                }
            }
            if state.is_none() {
                // Hint goes to stderr so `--json` stdout stays parseable.
                eprintln!(
                    "start it with `coven daemon start` (optional — `coven run` works without it)"
                );
            }
        }
        DaemonCommand::Stop => {
            if daemon::stop_background_server(&home)? {
                println!("Coven daemon: stopped");
            } else {
                println!("Coven daemon: was not running");
            }
        }
        DaemonCommand::Serve {
            managed_started_at,
            tcp,
            allow_host,
        } => {
            let started_at = managed_started_at.unwrap_or_else(current_timestamp);
            #[cfg(unix)]
            {
                daemon::serve_forever(&home, started_at, tcp.as_deref(), &allow_host)?;
            }
            #[cfg(windows)]
            {
                daemon::serve_forever(&home, started_at, tcp.as_deref(), &allow_host)?;
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = started_at;
                let _ = tcp;
                let _ = allow_host;
                anyhow::bail!(
                    "coven daemon server is only implemented on Unix-like systems and Windows for now"
                );
            }
        }
    }
    Ok(())
}

fn run_ward_command(command: WardCommand) -> Result<()> {
    match command {
        WardCommand::Pending { id, json } => {
            return observe::run_ward_pending(id.as_deref(), json);
        }
        WardCommand::Approve { id, note, json } => {
            return ward_decision::run(
                &id,
                ward_decision::WardDecision::Approve,
                note.as_deref(),
                json,
            );
        }
        WardCommand::Reject { id, note, json } => {
            return ward_decision::run(
                &id,
                ward_decision::WardDecision::Reject,
                note.as_deref(),
                json,
            );
        }
        WardCommand::Audit {
            familiar,
            limit,
            event,
            json,
        } => {
            return observe::run_ward_audit(&familiar, limit, event.as_deref(), json);
        }
        WardCommand::AuditCensus {
            max_audit_rows,
            json,
        } => {
            return ward_audit_census::run(&coven_home_dir()?, max_audit_rows, json);
        }
        WardCommand::Migrate {
            familiar,
            fingerprint,
            apply,
        } => {
            let home = coven_home_dir()?;
            let report = ward_migrate::run_migration(
                &home,
                ward_migrate::WardMigrateOptions {
                    familiar,
                    fingerprint,
                    apply,
                },
            )?;
            ward_migrate::print_report(&report);
            if report.has_errors() {
                bail!(
                    "one or more Ward migrations failed or were unmigratable; see the report above for per-familiar details"
                );
            }
        }
    }
    Ok(())
}

/// Machine-readable form of `coven daemon status`. Field names are stable
/// snake_case; `pid`, `socket`, and `started_at` are null when stopped.
fn render_daemon_status_json(state: Option<&daemon::DaemonStatusState>) -> Result<String> {
    let value = match state {
        Some(daemon::DaemonStatusState::Running(status)) => {
            let health = api::health_response(Some(status.clone()));
            serde_json::json!({
                "status": "running",
                "ok": health.ok,
                "pid": status.pid,
                "socket": status.socket,
                "started_at": status.started_at,
            })
        }
        Some(daemon::DaemonStatusState::Stale(status)) => serde_json::json!({
            "status": "stale",
            "ok": false,
            "pid": status.pid,
            "socket": status.socket,
            "started_at": status.started_at,
        }),
        None => serde_json::json!({
            "status": "stopped",
            "ok": false,
            "pid": null,
            "socket": null,
            "started_at": null,
        }),
    };
    serde_json::to_string_pretty(&value).context("failed to serialize daemon status as JSON")
}

fn harness_launch_mode_for_stdio(harness_id: &str) -> harness::HarnessLaunchMode {
    harness_launch_mode(
        harness_id,
        io::stdin().is_terminal(),
        io::stdout().is_terminal(),
        cfg!(windows),
    )
}

fn harness_launch_mode(
    harness_id: &str,
    stdin_is_terminal: bool,
    stdout_is_terminal: bool,
    is_windows: bool,
) -> harness::HarnessLaunchMode {
    // `codex <prompt>` opens the long-lived interactive TUI. Under Coven's
    // Windows ConPTY bridge that child can remain alive without reliably
    // rendering or persisting its answer. The one-shot `codex exec` path is
    // supported already and exits after printing the response, so prefer it
    // for prompted Windows runs even when Coven itself owns a terminal.
    if is_windows && harness_id == "codex" {
        harness::HarnessLaunchMode::NonInteractive
    } else if stdin_is_terminal && stdout_is_terminal {
        harness::HarnessLaunchMode::Interactive
    } else {
        harness::HarnessLaunchMode::NonInteractive
    }
}

fn run_harness_attached(
    command: &pty_runner::HarnessCommand,
    launch_mode: harness::HarnessLaunchMode,
    stream_json: bool,
) -> Result<pty_runner::PtyRunResult> {
    run_harness_attached_observed(command, launch_mode, stream_json, None)
}

fn run_harness_attached_observed(
    command: &pty_runner::HarnessCommand,
    launch_mode: harness::HarnessLaunchMode,
    stream_json: bool,
    observer: Option<pty_runner::AttachedOutputObserver>,
) -> Result<pty_runner::PtyRunResult> {
    #[cfg(windows)]
    if launch_mode == harness::HarnessLaunchMode::NonInteractive {
        if let Some(observer) = observer {
            return pty_runner::run_piped_attached_observed(command, observer);
        }
        return pty_runner::run_piped_attached(command, stream_json);
    }
    #[cfg(not(windows))]
    let _ = (launch_mode, stream_json);
    pty_runner::run_attached_observed(command, observer)
}

/// Lock stdout, emit one stream-JSON frame, release. Per-frame locking keeps
/// us from holding the lock across `pty_runner::run_attached`, which writes
/// the harness's own stdout through the same handle.
fn emit_stream_event(event: &stream_json::Event) -> Result<()> {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    stream_json::emit_event(&mut handle, event)?;
    Ok(())
}

fn should_synthesize_stream_user_event(
    stream_json: bool,
    expanded_prompt: &str,
    detach: bool,
    stream_harness_passthrough: bool,
) -> bool {
    stream_json && !expanded_prompt.is_empty() && (detach || !stream_harness_passthrough)
}

/// Doctor-style commands print their findings and exit 1 directly so scripts
/// can gate on them (`coven doctor && …`); routing an Err through anyhow
/// would append a redundant `Error:` line after output that already explains
/// the failure.
pub(crate) fn exit_checks_failed() -> ! {
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    std::process::exit(1);
}

/// Exit with the failed session's exit code so scripts can gate on
/// `coven run ... && next-step`. The ledger has already recorded the failure
/// and, on stream paths, the JSONL result event has already been emitted.
fn exit_with_session_code(
    exit_code: i32,
    stream_json: bool,
    owner: store::direct_owner::Owner,
) -> ! {
    // process::exit skips destructors. The terminal result is already durable,
    // so discard the marker here as on a normal return.
    drop(owner);
    if !stream_json {
        eprintln!("session failed (exit code {exit_code})");
    }
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    std::process::exit(exit_code);
}

fn continuation_sibling_record(
    source: &store::SessionRecord,
    id: String,
    now: String,
) -> store::SessionRecord {
    session_launch::new_session_record(session_launch::NewSessionParams {
        id,
        project_root: source.project_root.clone(),
        harness: source.harness.clone(),
        title: source.title.clone(),
        status: DEFAULT_SESSION_STATUS.to_string(),
        now,
        conversation_id: Some(
            source
                .conversation_id
                .clone()
                .unwrap_or_else(|| source.id.clone()),
        ),
        familiar_id: source.familiar_id.clone(),
        execution_binding: None,
        labels: source.labels.clone(),
        visibility: Some(source.visibility.clone()),
    })
}

/// Shared CAS gate for every local launch path (direct `coven run`/`coven
/// launch` and patch-repair sessions): flips a `created` row to `running`
/// and only then invokes `runner` to spawn the harness. If sacrifice (or
/// anything else) has already moved or deleted the row, activation fails and
/// `runner` is never called, so an untracked harness can't outlive its row.
fn activate_direct_launch_with_runner<T>(
    conn: &rusqlite::Connection,
    session_id: &str,
    runner: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let activated = store::update_session_status_if_current(
        conn,
        session_id,
        DEFAULT_SESSION_STATUS,
        RUNNING_SESSION_STATUS,
        None,
        &current_timestamp(),
    )?;
    if !activated {
        match store::get_session(conn, session_id)? {
            Some(session) => bail!(
                "launch session `{session_id}` could not be activated from \
                 `{DEFAULT_SESSION_STATUS}` to `{RUNNING_SESSION_STATUS}` because its status is \
                 `{}`; harness was not started",
                session.status
            ),
            None => bail!(
                "launch session `{session_id}` could not be activated from \
                 `{DEFAULT_SESSION_STATUS}` to `{RUNNING_SESSION_STATUS}` because its row no \
                 longer exists; harness was not started"
            ),
        }
    }
    runner()
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    harness_id: &str,
    prompt_args: &[String],
    cwd: Option<&Path>,
    title: Option<&str>,
    detach: bool,
    continue_session: Option<&str>,
    labels: Vec<String>,
    visibility: Option<&str>,
    archive: bool,
    familiar_id: Option<&str>,
    caller_familiar: Option<&str>,
    parent_session: Option<&str>,
    model: Option<&str>,
    think: bool,
    speed: Option<&str>,
    fast_mode: bool,
    max_turns: Option<u32>,
    no_cache: bool,
    permission: Option<&str>,
    add_dirs: Vec<String>,
    stream_json: bool,
    stream_json_input: bool,
    retain_final_reply: bool,
    context_admission: Option<&Path>,
    write_scope: Option<&Path>,
    chat_workspace_policy_v1: Option<&Path>,
    chat_input_directory: Option<&Path>,
) -> Result<()> {
    let context_admission = context_admission
        .map(chat_context_admission::Request::read)
        .transpose()?;
    // `stream_json_input` is consumed by the claude pass-through in 4.4; for
    // non-stream harnesses it has no effect on this path.
    let prompt = if prompt_args.is_empty() {
        String::new()
    } else {
        joined_prompt(prompt_args)?
    };

    if prompt_args.is_empty() && continue_session.is_none() {
        anyhow::bail!("nothing to do; pass a prompt, or use --continue [ID] to resume a session");
    }
    if detach && continue_session.is_some() {
        anyhow::bail!("--detach and --continue are mutually exclusive");
    }

    let chat_policy = if let Some(file) = chat_workspace_policy_v1 {
        anyhow::ensure!(stream_json && !detach && permission.is_none() && add_dirs.is_empty() && write_scope.is_none() && context_admission.is_none(),
            "Chat workspace access requires streamed execution without separate permission, add-dir, write-scope or context options");
        anyhow::ensure!(
            harness_id == engine::ENGINE_HARNESS_ID && cfg!(target_os = "macos"),
            "This engine cannot verify workspace write access on this host. Use an updated Coven Code on macOS, or select an engine with verified workspace access."
        );
        let cwd = cwd.unwrap_or(Path::new("."));
        let policy = chat_workspace_policy::ChatWorkspacePolicy::read(file, cwd)?;
        policy.require_protected(file)?;
        policy.require_protected(&std::env::current_exe()?)?;
        if let Some(directory) = chat_input_directory {
            anyhow::ensure!(
                directory.is_absolute() && directory.is_dir(),
                "Chat input folder is unavailable"
            );
            policy.require_protected(directory)?;
        }
        Some((file, policy))
    } else {
        None
    };
    let mut budget_engine = if max_turns.is_some() {
        Some(run_budget::negotiate_with_options(
            harness_id, max_turns, no_cache,
        )?)
    } else {
        None
    };
    let selected_harness =
        session_launch::validate_harness(harness_id, session_launch::HarnessCheck::Available)?;
    anyhow::ensure!(
        !retain_final_reply || selected_harness.capabilities.stream,
        "--retain-final-reply requires a native stream harness"
    );
    if chat_policy.is_some() {
        anyhow::ensure!(
            selected_harness.source == "bundled" && selected_harness.capabilities.stream,
            "Workspace access requires the built-in Coven Code adapter."
        );
    }
    let current_dir = std::env::current_dir().context("failed to read current directory")?;
    let session_launch::LaunchPaths { project_root, cwd } =
        session_launch::resolve_launch_paths(&current_dir, cwd).map_err(|error| match error {
            session_launch::LaunchPathError::ProjectRoot(error) => error.context(format!(
                "failed to resolve project root from {}",
                current_dir.display()
            )),
            session_launch::LaunchPathError::Cwd(error) => error.context("failed to resolve cwd"),
        })?;
    if let Some(admission) = &context_admission {
        admission.check_launch(
            harness_id,
            model,
            familiar_id,
            &project_root,
            continue_session.is_some(),
        )?;
        let mut policy = serde_json::json!({
            "permission": permission, "addDirs": add_dirs,
            "think": think, "speed": speed,
        });
        // Named only when asked for, so an intent that never mentions the
        // extra cost cannot admit a run that has it.
        if fast_mode {
            policy["fastMode"] = serde_json::json!(true);
        }
        admission.check_policy(&policy)?;
        if let Some(session_id) = continue_session {
            admission.check_session_target(session_id)?;
        }
        // Reference-free expansion is the original prompt. Reject before
        // opening the store or reading prompt references or familiar identity.
        match admission.reject_cli_dispatch(&prompt, || Ok(prompt.clone()))? {}
    }
    let maintenance_writer = acquire_session_writer(&project_root, "session")?;
    let coven_home = coven_home_dir()?;
    let store_path = coven_store_path()?;
    let conn = store::open_store(&store_path)?;
    let now = UtcTime::now().nanos_z();

    // Expand @path / @T-<id> / @@search refs before dispatching to the harness.
    // Keep the original `prompt` for session title and human-facing output so titles
    // aren't blown out by inlined file content.
    let expanded_prompt = if prompt.is_empty() {
        String::new()
    } else {
        prompt_refs::expand_all(&cwd, &conn, &prompt)?
    };

    // Resolve familiar identity and build effective prompt.
    // For harnesses with a dedicated --system-prompt flag, identity is injected
    // via that flag in build_harness_command_with_conversation; the prompt stays
    // clean. For harnesses without one (Codex), we prepend a bracketed identity
    // preamble to the prompt here so the integration layer remains harness-agnostic.
    let familiar_ctx = session_launch::resolve_familiar(&coven_home, familiar_id).map_err(
        |error| match error {
            // A recorded call names its refusals by stable code.
            session_launch::FamiliarError::Unknown { error, .. } if caller_familiar.is_some() => {
                coven_calls::rejection::error(
                    coven_calls::rejection::UNKNOWN_FAMILIAR,
                    format!("{error:#}"),
                )
            }
            error => error.into_error(),
        },
    )?;
    // Checked before the session row exists: a refused call starts nothing.
    let run_call = coven_calls::check_run_call(
        &coven_home,
        &conn,
        familiar_ctx.as_ref().map(|familiar| familiar.id.as_str()),
        caller_familiar,
        parent_session,
    )?;
    let spec = Some(&selected_harness);

    // Resolve the requested model. Cave sends a provider-qualified id; the
    // selected adapter applies its declared strip_provider/preserve transform
    // before forwarding to the native model mechanism. `system.init` still
    // echoes the requested id verbatim so Cave can confirm acceptance with an
    // exact match. Adapters that declare no model mechanism warn (don't error)
    // so a selection degrades gracefully. A blank value is ignored.
    let requested_model: Option<&str> = model.map(str::trim).filter(|m| !m.is_empty());
    let requested_speed = speed.map(harness::HarnessSpeed::parse).transpose()?;
    // Resolve the requested sandbox/permission policy. It forwards to the
    // harness's native flag (codex `--sandbox`, claude `--permission-mode`) so
    // the composer's Access chip is enforced. Harnesses that declare no sandbox
    // mechanism warn (don't error) so a selection degrades gracefully. Absent
    // (`None`) leaves the harness at its default (equivalent to `full`).
    let requested_permission = permission.map(harness::Permission::parse).transpose()?;
    if let (Some(requested), Some(s)) = (requested_model, spec.as_ref()) {
        if !s.supports_model() {
            eprintln!(
                "warning: harness `{}` declares no model mechanism; --model {} is ignored \
                 (declare model_flag or model_arg_template in the adapter manifest to enable it)",
                s.id, requested
            );
        }
    }
    if stream_json_input
        && harness::declared_stream_protocol(&selected_harness.id)
            != harness::StreamProtocol::ClaudeStreamJson
    {
        anyhow::bail!(
            "harness `{}` cannot take --stream-json-input: its stream protocol is not Claude's \
             stream-json, and Coven does not forward stdin turns to it yet. Run one prompt per \
             `coven run {} --stream-json`.",
            selected_harness.id,
            selected_harness.id
        );
    }
    if think && !harness::harness_supports_think(&selected_harness.id) {
        eprintln!(
            "warning: harness `{}` does not support --think; ignoring the request",
            selected_harness.id
        );
    }
    if let Some(speed) = requested_speed {
        if !harness::harness_supports_speed(&selected_harness.id) {
            eprintln!(
                "warning: harness `{}` does not support --speed {}; ignoring the request",
                selected_harness.id,
                match speed {
                    harness::HarnessSpeed::Fast => "fast",
                    harness::HarnessSpeed::Balanced => "balanced",
                    harness::HarnessSpeed::Thorough => "thorough",
                }
            );
        }
    }
    if fast_mode {
        if !harness::harness_supports_fast_mode(&selected_harness.id) {
            eprintln!(
                "warning: harness `{}` does not support --fast-mode; ignoring the request",
                selected_harness.id
            );
        } else if !stream_json
            && harness_launch_mode_for_stdio(&selected_harness.id)
                == harness::HarnessLaunchMode::Interactive
        {
            eprintln!(
                "warning: --fast-mode applies to runs without a terminal; type /fast in this \
                 session to turn it on"
            );
        }
    }
    if let (Some(requested), Some(s)) = (requested_permission, spec.as_ref()) {
        if !s.supports_permission() {
            eprintln!(
                "warning: harness `{}` declares no sandbox mechanism; --permission {} is ignored \
                 (declare a sandbox mapping in the adapter to enable it)",
                s.id,
                requested.as_str()
            );
        }
    }
    // Requested additional trusted directories. Blank entries are skipped by
    // the arg builder; harnesses that declare no add-dir mechanism warn
    // (don't error) so a grant degrades gracefully instead of failing the run.
    let requested_add_dirs: Vec<String> = add_dirs
        .iter()
        .map(|dir| dir.trim().to_string())
        .filter(|dir| !dir.is_empty())
        .collect();
    if let Some(s) = spec.as_ref() {
        if !requested_add_dirs.is_empty() && !s.supports_add_dir() {
            eprintln!(
                "warning: harness `{}` declares no add-dir mechanism; --add-dir is ignored \
                 (declare add_dir_flag in the adapter manifest to enable it)",
                s.id
            );
        }
    }
    let scoped_policy = write_scope
        .map(|file| {
            anyhow::ensure!(
                harness_id == "claude" && stream_json && !detach,
                "writeScope requires a Claude streamed launch"
            );
            anyhow::ensure!(
                requested_permission.is_none() && requested_add_dirs.is_empty(),
                "writeScope cannot be combined with permission or add-dir options"
            );
            claude_write_scope::ClaudeWriteScope::read(file, &cwd)
                .map(harness::LaunchPolicy::ClaudeScopedWrite)
        })
        .transpose()?;
    let launch_options = harness::HarnessLaunchOptions {
        model: requested_model,
        think,
        speed: requested_speed,
        fast_mode,
        max_turns,
        permission: requested_permission,
        add_dirs: &requested_add_dirs,
        launch_policy: scoped_policy.as_ref(),
    };

    let effective_prompt = match (&familiar_ctx, spec.as_ref()) {
        (Some(f), Some(s)) if s.system_prompt_flag.is_none() && !expanded_prompt.is_empty() => {
            format!(
                "{preamble}\n\n{prompt}",
                preamble = f.identity_preamble(),
                prompt = expanded_prompt
            )
        }
        _ => expanded_prompt.clone(),
    };

    // Resolve --continue: explicit id, "" (latest), or None (new session).
    let resumed_id: Option<String> = match continue_session {
        None => None,
        Some("") => {
            let latest = store::latest_active_for_project(
                &conn,
                project_root.to_str().unwrap_or(""),
                &selected_harness.id,
            )?;
            if latest.is_none() {
                anyhow::bail!(
                    "no active session to continue in {}; pass an explicit --continue <ID> or omit the flag",
                    project_root.display(),
                );
            }
            latest
        }
        Some(id) => Some(id.to_string()),
    };

    let (record, resumed_from) = if let Some(ref id) = resumed_id {
        let existing = match store::get_session(&conn, id)? {
            Some(record) => Some(record),
            None => store::get_latest_session_by_conversation_id(&conn, id)?,
        };
        match existing {
            Some(source) => {
                if source.harness != selected_harness.id {
                    anyhow::bail!(
                        "session `{id}` uses harness `{}` but requested harness `{}`; continue it with the matching harness",
                        source.harness,
                        selected_harness.id,
                    );
                }
                if let Some(call) = &run_call {
                    if source.familiar_id.as_deref()
                        != Some(call.callee_familiar_id.as_str())
                    {
                        return Err(coven_calls::rejection::error(
                            "continue_familiar_mismatch",
                            format!(
                                "continued session `{id}` belongs to familiar `{}`, but this call names `{}` as its callee",
                                source.familiar_id.as_deref().unwrap_or("<none>"),
                                call.callee_familiar_id
                            ),
                        ));
                    }
                }
                (
                    continuation_sibling_record(&source, Uuid::new_v4().to_string(), now.clone()),
                    Some(source),
                )
            }
            None => anyhow::bail!(
                "session `{}` not found in local store; run `coven sessions --all` to list session ids",
                id
            ),
        }
    } else {
        let r = session_launch::new_session_record(session_launch::NewSessionParams {
            id: Uuid::new_v4().to_string(),
            project_root: project_root.to_string_lossy().into_owned(),
            harness: selected_harness.id.to_string(),
            title: session_title(title, &prompt),
            status: DEFAULT_SESSION_STATUS.to_string(),
            now,
            conversation_id: None,
            familiar_id: familiar_ctx.as_ref().map(|f| f.id.clone()),
            execution_binding: None,
            labels,
            visibility: visibility.map(str::to_string),
        });
        (r, None)
    };
    let is_resume = resumed_from.is_some();
    let resume_group_id = resumed_from.as_ref().map(|source| {
        source
            .conversation_id
            .clone()
            .unwrap_or_else(|| source.id.clone())
    });

    // Direct ownership is per ledger row, independent of the engine history
    // lock below. Take it before any of the insertion paths can publish the row.
    let session_owner = store::direct_owner::claim(&coven_home, &record.id)?;

    // Held until this process exits, so a later start sees this run as live.
    let mut _fresh_owner = None;
    let engine_claim = if selected_harness.id == engine::ENGINE_HARNESS_ID {
        if let Some(engine_session_id) = resume_group_id.as_deref() {
            run_budget::state::start(
                &conn,
                &coven_home,
                &record,
                engine_session_id,
                max_turns.is_some(),
                &mut budget_engine,
            )?
        } else {
            if budget_engine.is_some() {
                _fresh_owner = Some(run_budget::state::start_fresh(&conn, &coven_home, &record)?);
            } else {
                store::insert_session(&conn, &record)?;
            }
            None
        }
    } else {
        store::insert_session(&conn, &record)?;
        None
    };

    if !stream_json {
        println!(
            "Coven session {}",
            if is_resume { "resumed" } else { "created" }
        );
        println!("  id:      {}", record.id);
        println!("  harness: {}", record.harness);
        println!("  cwd:     {}", cwd.display());
        println!("  title:   {}", record.title);
    }

    let stream_started = std::time::Instant::now();
    if stream_json && chat_policy.is_none() {
        emit_stream_event(&stream_json::Event::System(stream_json::System {
            subtype: "init".into(),
            cwd: cwd.to_string_lossy().into_owned(),
            session_id: record.id.clone(),
            tools: Vec::new(),
            agent_mode: None,
            model: requested_model.map(str::to_string),
            permission: if scoped_policy.is_some() {
                Some("workspace-write".into())
            } else {
                requested_permission.map(|p| p.as_str().to_string())
            },
        }))?;
    }

    // We synthesize the `user` event only on paths where the harness will
    // *not* emit it itself: detach (no harness runs) and codex / generic
    // non-stream harnesses. Native pass-through skips this so we don't
    // duplicate the user message the harness echoes through its protocol.
    let stream_harness_passthrough = (stream_json || max_turns.is_some() || engine_claim.is_some())
        && selected_harness.capabilities.stream;
    let synthesize_user_event = should_synthesize_stream_user_event(
        stream_json,
        &expanded_prompt,
        detach,
        stream_harness_passthrough,
    );

    if detach {
        if archive {
            eprintln!("warning: --archive ignored in --detach mode (session was never launched)");
        }
        if !stream_json {
            println!("\nDetached mode: session was recorded but the harness was not spawned.");
            println!("View it later with `coven sessions`.");
        } else {
            if synthesize_user_event {
                emit_stream_event(&stream_json::Event::User(stream_json::UserMessage {
                    message: stream_json::MessageBody {
                        role: "user".into(),
                        content: vec![stream_json::ContentBlock::Text {
                            text: expanded_prompt.clone(),
                        }],
                    },
                    session_id: record.id.clone(),
                    parent_tool_use_id: None,
                }))?;
            }
            emit_stream_event(&stream_json::Event::Result(stream_json::RunResult {
                subtype: "success".into(),
                duration_ms: stream_started.elapsed().as_millis() as u64,
                is_error: false,
                num_turns: 1,
                session_id: record.id.clone(),
                harness_session_id: None,
                error: None,
                usage: None,
            }))?;
        }
        return Ok(());
    }

    activate_direct_launch_with_runner(&conn, &record.id, || Ok(()))?;

    // Record the call once the session is live, and before the harness can
    // produce anything. A call that cannot be recorded or announced does not
    // run: the caller asked for a record it can follow.
    let recorded_call = match &run_call {
        None => false,
        Some(call) => {
            let announced = coven_calls::emit_running_from(
                &coven_home,
                &conn,
                &call.caller_familiar_id,
                &call.callee_familiar_id,
                &prompt,
                Some(record.id.as_str()),
                call.parent_session_id.as_deref(),
            )
            .and_then(|call_id| {
                if stream_json {
                    emit_stream_event(&stream_json::Event::CovenCall(stream_json::CovenCall {
                        call_id,
                        session_id: record.id.clone(),
                        caller_familiar_id: call.caller_familiar_id.clone(),
                        callee_familiar_id: call.callee_familiar_id.clone(),
                        parent_session_id: call.parent_session_id.clone(),
                    }))
                } else {
                    let stdout = io::stdout();
                    let mut handle = stdout.lock();
                    writeln!(handle, "  call:    {call_id}")
                        .and_then(|()| handle.flush())
                        .context("failed to announce the Coven Call")
                }
            });
            if let Err(error) = announced {
                store::update_session_status(
                    &conn,
                    &record.id,
                    FAILED_SESSION_STATUS,
                    None,
                    &current_timestamp(),
                )?;
                coven_calls::settle_session_or_warn(&coven_home, &conn, &record.id, None);
                let error = coven_calls::rejection::error(
                    coven_calls::rejection::RECORD_FAILED,
                    format!("the Coven Call could not be recorded; the harness was not started: {error:#}"),
                );
                // The stream has begun, so it ends like every failed run.
                // Preserve the refusal even if stdout is already closed.
                if stream_json {
                    let _ =
                        emit_stream_event(&stream_json::Event::Result(stream_json::RunResult {
                            subtype: "error_during_execution".into(),
                            duration_ms: stream_started.elapsed().as_millis() as u64,
                            is_error: true,
                            num_turns: 1,
                            session_id: record.id.clone(),
                            harness_session_id: None,
                            error: Some(format!("{error:#}")),
                            usage: None,
                        }));
                }
                return Err(error);
            }
            true
        }
    };
    // From here the run owns an open call. Each place that gives the session
    // its final status closes it; an error return that reaches none of them
    // ends the session and the call as failed when this is dropped.
    let open_call =
        recorded_call.then(|| coven_calls::OpenRunCall::new(&coven_home, &conn, &record.id));
    let settle_call = |reply: Option<&str>| {
        if let Some(call) = &open_call {
            call.settle(reply);
        }
    };

    // Native stream-json harnesses pipe their JSONL events through ours between
    // the init/result frames we already emit. Codex's declared non-stream
    // JSONL protocol is one-shot and is bridged below after command
    // construction; other non-stream harnesses take the captured PTY path so
    // stdout stays JSONL-only.
    if stream_harness_passthrough {
        let privacy_config = privacy::load_config(&coven_home).unwrap_or_default();
        let stdout = io::stdout();
        let mut handle: Box<dyn Write + '_> = if stream_json {
            Box::new(stdout.lock())
        } else {
            Box::new(run_budget::HumanOutput::new(stdout.lock()))
        };
        // A recorded call reads its result from passing frames independently
        // of the optional final reply in the session event log.
        let reply = coven_calls::TappedReply::default();
        if recorded_call {
            handle = Box::new(reply.tap(handle));
        }
        let stream_conversation_hint =
            if let Some(claim) = engine_claim.as_ref().filter(|claim| claim.start_new) {
                harness::ConversationHint::Init {
                    id: claim.engine_session_id.clone(),
                }
            } else if is_resume {
                harness::ConversationHint::Resume {
                    id: resume_group_id
                        .as_ref()
                        .expect("resume group exists")
                        .clone(),
                }
            } else {
                harness::ConversationHint::Init {
                    id: record.id.clone(),
                }
            };
        let familiar_for_args = spec
            .as_ref()
            .filter(|s| s.system_prompt_flag.is_some())
            .and(familiar_ctx.as_ref());
        let command = pty_runner::build_stream_harness_command_with_conversation(
            &selected_harness.id,
            &effective_prompt,
            &cwd,
            stream_json_input,
            Some(&stream_conversation_hint),
            familiar_for_args,
            launch_options,
        );
        let mut final_reply = retain_final_reply.then(final_reply::FinalReply::default);
        let stream_exit = command.and_then(|mut command| {
            if let Some(negotiated) = &budget_engine {
                command.bind_run_budget_engine(negotiated);
            }
            apply_maintenance_participant(&mut command, maintenance_writer.as_ref())?;
            if let Some((file, policy)) = &chat_policy {
                command.bind_chat_workspace_policy(file, policy)?;
            }
            pty_runner::stream_harness_with_chat_policy(
                &command,
                chat_policy.as_ref().map(|(_, policy)| policy),
                stream_json_input,
                &selected_harness.id,
                &record.id,
                &privacy_config,
                &mut handle,
                final_reply.as_mut(),
            )
        });
        drop(handle);
        let persist_terminal =
            |status: &'static str, exit_code, failure, output: Option<String>| {
                event_writer::EventWriter::start(coven_home.clone())
                    .and_then(|writer| {
                        // Still attempt the terminal event if retaining the reply failed.
                        let retained = output
                            .map(|data| writer.record_output(&record.id, data))
                            .transpose();
                        writer.record_exit_with_error(
                            &record.id,
                            pty_runner::PtyRunResult { status, exit_code },
                            failure,
                        )?;
                        anyhow::ensure!(
                            retained? != Some(false),
                            "final reply could not be retained"
                        );
                        Ok(())
                    })
                    .context("failed to persist native stream evidence")
            };
        let stream_exit = match stream_exit {
            Ok(exit) => exit,
            Err(error) => {
                let retained = if let Some(evidence) =
                    error.downcast_ref::<pty_runner::NativeReceiptEvidence>()
                {
                    let confirmed = run_budget::validate_applied(
                        &evidence.receipt,
                        max_turns,
                        engine_claim.as_ref(),
                    )
                    .is_ok();
                    // A one-shot result is its last query. For a stream-input
                    // disconnect, unread later input/output may exist: retain
                    // identity and evidence without promising safe resumption.
                    run_budget::state::retain(
                        &conn,
                        &record.id,
                        &evidence.receipt,
                        engine_claim.as_ref(),
                        confirmed && !stream_json_input,
                    )
                } else {
                    Ok(())
                };
                store::update_session_status(
                    &conn,
                    &record.id,
                    FAILED_SESSION_STATUS,
                    None,
                    &current_timestamp(),
                )?;
                // Before the terminal event: recording it closes a call that
                // is still open, and it has no reply to give.
                settle_call(reply.take().as_deref());
                let failure =
                    pty_runner::native_failure_text(&format!("{error:#}"), &privacy_config);
                let persistence =
                    persist_terminal(FAILED_SESSION_STATUS, None, Some(failure.clone()), None);
                // The original protocol/runner error remains primary even if
                // the consumer also closed stdout before the terminal frame.
                if stream_json {
                    let _ =
                        emit_stream_event(&stream_json::Event::Result(stream_json::RunResult {
                            subtype: "error_during_execution".into(),
                            duration_ms: stream_started.elapsed().as_millis() as u64,
                            is_error: true,
                            num_turns: 1,
                            session_id: record.id.clone(),
                            harness_session_id: None,
                            error: Some(failure),
                            usage: None,
                        }));
                }
                if let Err(retention_error) = retained {
                    return Err(error.context(format!(
                        "failed to retain engine receipt: {retention_error:#}"
                    )));
                }
                if let Err(persistence_error) = persistence {
                    return Err(error.context(format!("{persistence_error:#}")));
                }
                return Err(error);
            }
        };
        let mut budget_result = stream_exit.budget_result.clone();
        let mut confirmation_error = match budget_result.as_ref() {
            Some(_) if !stream_exit.budget_queries_complete => Some(
                "The streamed engine did not confirm a saved result for all forwarded input; unfinished work cannot safely continue.".to_owned()
            ),
            Some(receipt) => run_budget::validate_applied(receipt, max_turns, engine_claim.as_ref()).err().map(|error| error.to_string()),
            None if (max_turns.is_some() || engine_claim.is_some()) && stream_exit.harness_error.is_none() && stream_exit.exit_code == 0 =>
                Some("The engine did not confirm its applied budget and saved continuation; unfinished work is retained.".to_owned()),
            None => None,
        };
        if let Some(receipt) = budget_result.as_mut() {
            let confirmed = confirmation_error.is_none();
            if let Err(error) = run_budget::state::retain(
                &conn,
                &record.id,
                receipt,
                engine_claim.as_ref(),
                confirmed,
            ) {
                confirmation_error = Some(format!(
                    "Failed to retain verified engine continuation: {error:#}"
                ));
            }
            if confirmation_error.is_some() {
                receipt.continuation.resumable = false;
            }
        }
        if !stream_exit.budget_queries_complete {
            // Its receipt belongs to an earlier query. Keep it as durable
            // evidence above, but do not present its outcome/count as the
            // final unconfirmed query's applied result.
            budget_result = None;
        }
        let exit_code = if confirmation_error.is_some() {
            1
        } else {
            stream_exit.exit_code
        };
        let is_error = exit_code != 0
            || stream_exit.harness_error.is_some()
            || budget_result
                .as_ref()
                .is_some_and(|receipt| receipt.is_error);
        let status = if is_error { "failed" } else { "completed" };
        // A non-zero exit without a harness `result` frame used to reach
        // clients as `error: null` and leave the ledger empty (#1268). Carry
        // the harness's own error text, or its exit code plus a bounded
        // stderr tail, on both the result frame and the terminal event.
        let failure = is_error.then(|| {
            pty_runner::native_failure_text(
                &confirmation_error
                    .clone()
                    .unwrap_or_else(|| stream_exit.failure_summary(&selected_harness.id)),
                &privacy_config,
            )
        });
        if !is_resume && !selected_harness.capabilities.preassigned_session_id {
            if let Some(thread_id) = stream_exit.harness_session_id.as_deref() {
                store::update_session_conversation_id(
                    &conn,
                    &record.id,
                    thread_id,
                    &current_timestamp(),
                )?;
            }
        }
        store::update_session_status(
            &conn,
            &record.id,
            status,
            Some(exit_code),
            &current_timestamp(),
        )?;
        // Persist independently of stdout delivery. A disconnected client
        // must not erase terminal evidence from the session ledger.
        // Settle a recorded call before the terminal event closes it.
        settle_call(reply.take().as_deref());
        let output = final_reply
            .filter(|_| !is_error)
            .and_then(final_reply::FinalReply::into_output);
        let persistence = persist_terminal(status, Some(exit_code), failure.clone(), output);
        let terminal = stream_json::RunResult {
            subtype: if is_error {
                "error_during_execution".into()
            } else {
                "success".into()
            },
            duration_ms: stream_started.elapsed().as_millis() as u64,
            is_error,
            num_turns: 1,
            session_id: record.id.clone(),
            harness_session_id: stream_exit.harness_session_id.clone(),
            error: failure.clone(),
            usage: None,
        };
        let emission = if !stream_json {
            println!();
            if let Some(receipt) = budget_result.as_ref() {
                println!(
                    "Model rounds: {}/{} ({:?}).",
                    receipt.turn_budget.consumed,
                    receipt.turn_budget.max_turns,
                    receipt.turn_budget.source
                );
            }
            if let Some(error) = &failure {
                eprintln!("Run unfinished: {error}");
            }
            Ok(())
        } else if let Some(receipt) = budget_result.as_ref() {
            receipt.emit(terminal)
        } else {
            emit_stream_event(&stream_json::Event::Result(terminal))
        };
        persistence?;
        emission?;
        if archive {
            let archived_at = current_timestamp();
            store::archive_session(&conn, &record.id, &archived_at)?;
        }
        if is_error && exit_code != 0 {
            exit_with_session_code(exit_code, true, session_owner);
        }
        return Ok(());
    }

    if synthesize_user_event {
        emit_stream_event(&stream_json::Event::User(stream_json::UserMessage {
            message: stream_json::MessageBody {
                role: "user".into(),
                content: vec![stream_json::ContentBlock::Text {
                    text: expanded_prompt.clone(),
                }],
            },
            session_id: record.id.clone(),
            parent_tool_use_id: None,
        }))?;
    }

    let conversation_hint = if is_resume {
        // Cave historically resumes through Coven's stable ledger id. Codex
        // requires its own thread id, which we capture from `thread.started`
        // and persist as the conversation group after the first turn.
        let resume_id = resume_group_id.expect("resume group exists");
        Some(harness::ConversationHint::Resume { id: resume_id })
    } else {
        None
    };
    // Only pass familiar_ctx to the arg builder for harnesses that have a
    // system_prompt_flag (e.g. Claude). For harnesses without one (e.g. Codex)
    // the preamble is already embedded in effective_prompt — passing ctx here
    // too would produce a double-injection.
    let familiar_for_args = spec
        .as_ref()
        .filter(|s| s.system_prompt_flag.is_some())
        .and(familiar_ctx.as_ref());
    let launch_mode = if stream_json {
        // stream-json is a machine protocol: always launch one-shot.
        harness::HarnessLaunchMode::NonInteractive
    } else {
        harness_launch_mode_for_stdio(&selected_harness.id)
    };
    let command = if stream_json && selected_harness.id == "codex" {
        pty_runner::build_codex_json_harness_command_with_conversation(
            &selected_harness.id,
            &effective_prompt,
            &cwd,
            launch_mode,
            conversation_hint.as_ref(),
            familiar_for_args,
            launch_options,
        )
    } else {
        pty_runner::build_harness_command_with_conversation(
            &selected_harness.id,
            &effective_prompt,
            &cwd,
            launch_mode,
            conversation_hint.as_ref(),
            familiar_for_args,
            launch_options,
        )
    };
    let mut command = match command {
        Ok(command) => command,
        Err(error) => {
            store::update_session_status(
                &conn,
                &record.id,
                FAILED_SESSION_STATUS,
                None,
                &current_timestamp(),
            )?;
            settle_call(None);
            if stream_json {
                emit_stream_event(&stream_json::Event::Result(stream_json::RunResult {
                    subtype: "error_during_execution".into(),
                    duration_ms: stream_started.elapsed().as_millis() as u64,
                    is_error: true,
                    num_turns: 1,
                    session_id: record.id.clone(),
                    harness_session_id: None,
                    error: Some(format!("{error:#}")),
                    usage: None,
                }))?;
            }
            return Err(error);
        }
    };
    apply_maintenance_participant(&mut command, maintenance_writer.as_ref())?;
    if stream_json && selected_harness.id == "codex" {
        let output_session_id = record.id.clone();
        // This bridge stores no output events, so the call's result is the
        // last message handed to it here.
        let reply = std::rc::Rc::new(std::cell::RefCell::new(None::<String>));
        let last_reply = std::rc::Rc::clone(&reply);
        let outcome = pty_runner::stream_codex_json(&command, move |text| {
            *last_reply.borrow_mut() = Some(text.to_string());
            emit_stream_event(&stream_json::Event::Assistant(
                stream_json::AssistantMessage {
                    message: stream_json::MessageBody {
                        role: "assistant".into(),
                        content: vec![stream_json::ContentBlock::Text {
                            text: text.to_string(),
                        }],
                    },
                    session_id: output_session_id.clone(),
                    stop_reason: Some("end_turn".into()),
                },
            ))
        });
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                store::update_session_status(
                    &conn,
                    &record.id,
                    FAILED_SESSION_STATUS,
                    None,
                    &current_timestamp(),
                )?;
                settle_call(reply.borrow().as_deref());
                emit_stream_event(&stream_json::Event::Result(stream_json::RunResult {
                    subtype: "error_during_execution".into(),
                    duration_ms: stream_started.elapsed().as_millis() as u64,
                    is_error: true,
                    num_turns: 1,
                    session_id: record.id.clone(),
                    harness_session_id: None,
                    error: Some(format!("{error:#}")),
                    usage: None,
                }))?;
                return Err(error);
            }
        };
        if !is_resume {
            if let Some(thread_id) = outcome.harness_session_id.as_deref() {
                store::update_session_conversation_id(
                    &conn,
                    &record.id,
                    thread_id,
                    &current_timestamp(),
                )?;
            }
        }
        let is_error =
            outcome.error.is_some() || outcome.process.exit_code.is_some_and(|code| code != 0);
        store::update_session_status(
            &conn,
            &record.id,
            if is_error {
                FAILED_SESSION_STATUS
            } else {
                outcome.process.status
            },
            outcome.process.exit_code,
            &current_timestamp(),
        )?;
        settle_call(reply.borrow().as_deref());
        emit_stream_event(&stream_json::Event::Result(stream_json::RunResult {
            subtype: if is_error {
                "error_during_execution".into()
            } else {
                "success".into()
            },
            duration_ms: stream_started.elapsed().as_millis() as u64,
            is_error,
            num_turns: 1,
            session_id: record.id.clone(),
            harness_session_id: outcome.harness_session_id.clone(),
            error: outcome.error.clone(),
            usage: outcome.usage.clone(),
        }))?;
        if archive {
            let archived_at = current_timestamp();
            store::archive_session(&conn, &record.id, &archived_at)?;
        }
        if is_error {
            let exit_code = outcome
                .process
                .exit_code
                .filter(|code| *code != 0)
                .unwrap_or(1);
            exit_with_session_code(exit_code, true, session_owner);
        }
        return Ok(());
    }
    // Preserve the JSONL-only captured-output contract from #315 on
    // non-Windows platforms. Windows Codex must bypass ConPTY and use the
    // verified ordinary-pipe path so Cave receives a terminal response.
    let event_writer = if stream_json {
        None
    } else {
        Some(match event_writer::EventWriter::start(coven_home.clone()) {
            Ok(writer) => writer,
            Err(error) => {
                store::update_session_status(
                    &conn,
                    &record.id,
                    FAILED_SESSION_STATUS,
                    None,
                    &current_timestamp(),
                )?;
                settle_call(None);
                return Err(error).context("failed to start attached session event writer");
            }
        })
    };
    let output_pressured = Arc::new(AtomicBool::new(false));
    let output_observer = event_writer.as_ref().map(|event_writer| {
        let output_writer = event_writer.clone();
        let output_session_id = record.id.clone();
        let output_pressured = Arc::clone(&output_pressured);
        Box::new(move |chunk| {
            let text = String::from_utf8(chunk)
                .context("attached PTY observer received invalid UTF-8 output")?;
            match output_writer.record_output(&output_session_id, text)? {
                true => Ok(()),
                false => {
                    output_pressured.store(true, Ordering::Release);
                    Ok(())
                }
            }
        }) as pty_runner::AttachedOutputObserver
    });
    #[cfg(not(windows))]
    let attached = if stream_json {
        let output_session_id = record.id.clone();
        pty_runner::run_attached_captured(
            &command,
            Box::new(move |chunk| {
                let _ =
                    emit_stream_event(&stream_json::Event::Output(stream_json::HarnessOutput {
                        text: String::from_utf8_lossy(&chunk).into_owned(),
                        session_id: output_session_id.clone(),
                    }));
            }),
        )
    } else {
        run_harness_attached_observed(&command, launch_mode, false, output_observer)
    };
    #[cfg(windows)]
    let attached = if stream_json {
        let output_session_id = record.id.clone();
        pty_runner::run_piped_attached_captured(
            &command,
            pty_runner::WindowsCapture::for_harness(&selected_harness.id),
            Box::new(move |chunk| {
                let _ =
                    emit_stream_event(&stream_json::Event::Output(stream_json::HarnessOutput {
                        text: String::from_utf8_lossy(&chunk).into_owned(),
                        session_id: output_session_id.clone(),
                    }));
            }),
        )
    } else {
        run_harness_attached_observed(&command, launch_mode, false, output_observer)
    };
    if output_pressured.load(Ordering::Acquire) {
        eprintln!(
            "coven: event writer is pressured; some raw output for session `{}` was rejected",
            record.id
        );
    }

    match attached {
        Ok(result) => {
            let exit_event = event_writer
                .as_ref()
                .map(|event_writer| event_writer.record_exit(&record.id, result.clone()))
                .transpose();
            store::update_session_status(
                &conn,
                &record.id,
                result.status,
                result.exit_code,
                &current_timestamp(),
            )?;
            settle_call(None);
            exit_event?;
            if stream_json {
                let is_error = result.exit_code.is_some_and(|c| c != 0);
                emit_stream_event(&stream_json::Event::Result(stream_json::RunResult {
                    subtype: if is_error {
                        "error_during_execution".into()
                    } else {
                        "success".into()
                    },
                    duration_ms: stream_started.elapsed().as_millis() as u64,
                    is_error,
                    num_turns: 1,
                    session_id: record.id.clone(),
                    harness_session_id: None,
                    error: None,
                    usage: None,
                }))?;
            }
            if archive {
                let archived_at = current_timestamp();
                store::archive_session(&conn, &record.id, &archived_at)?;
                if !stream_json {
                    println!("\nArchived session {} at {archived_at}", record.id);
                }
            }
            if let Some(code) = result.exit_code.filter(|code| *code != 0) {
                exit_with_session_code(code, stream_json, session_owner);
            }
            Ok(())
        }
        Err(error) => {
            let exit_event = event_writer
                .as_ref()
                .map(|event_writer| {
                    event_writer.record_exit(
                        &record.id,
                        pty_runner::PtyRunResult {
                            status: FAILED_SESSION_STATUS,
                            exit_code: None,
                        },
                    )
                })
                .transpose();
            store::update_session_status(
                &conn,
                &record.id,
                FAILED_SESSION_STATUS,
                None,
                &current_timestamp(),
            )?;
            settle_call(None);
            if let Err(persistence_error) = exit_event {
                return Err(persistence_error).context(format!(
                    "failed to persist terminal event after attached run error: {error:#}"
                ));
            }
            if stream_json {
                emit_stream_event(&stream_json::Event::Result(stream_json::RunResult {
                    subtype: "error_during_execution".into(),
                    duration_ms: stream_started.elapsed().as_millis() as u64,
                    is_error: true,
                    num_turns: 1,
                    session_id: record.id.clone(),
                    harness_session_id: None,
                    error: Some(format!("{error:#}")),
                    usage: None,
                }))?;
            }
            Err(error)
        }
    }
}

/// Resolve a full session id or a unique id prefix to a session record.
/// Exact matches win; otherwise a single prefix match is accepted, an
/// ambiguous prefix lists the candidates, and a miss points at `coven
/// sessions` so the user can find a real id.
fn resolve_session_ref(
    conn: &rusqlite::Connection,
    reference: &str,
) -> Result<store::SessionRecord> {
    if let Some(session) = store::get_session(conn, reference)? {
        return Ok(session);
    }
    if !reference.is_empty() {
        let matches: Vec<store::SessionRecord> = store::list_sessions_including_archived(conn)?
            .into_iter()
            .filter(|session| session.id.starts_with(reference))
            .collect();
        match matches.len() {
            0 => {}
            1 => return Ok(matches.into_iter().next().expect("one match")),
            _ => {
                let ids: Vec<String> = matches
                    .iter()
                    .take(5)
                    .map(|session| session.id.clone())
                    .collect();
                anyhow::bail!(
                    "session id prefix `{reference}` is ambiguous; it matches: {}",
                    ids.join(", ")
                );
            }
        }
    }
    anyhow::bail!("session `{reference}` not found; run `coven sessions --all` to list session ids")
}

/// Remedy line for the archive/sacrifice "still running" refusals: a session
/// whose process died externally keeps status=running until daemon startup
/// recovery marks it orphaned.
const STALE_RUNNING_HINT: &str =
    "if its process is already gone, run `coven daemon restart` to mark it orphaned, then retry";

fn archive_session_command(session_id: &str) -> Result<()> {
    let store_path = coven_store_path()?;
    let conn = store::open_store(&store_path)?;
    let session = resolve_session_ref(&conn, session_id)?;
    let session_id = session.id.as_str();
    if session.status == RUNNING_SESSION_STATUS {
        anyhow::bail!(
            "session `{session_id}` is still running; kill it first with `coven kill {session_id}` ({STALE_RUNNING_HINT})"
        );
    }
    if session.archived_at.is_some() {
        println!("session was already archived; nothing to do");
        return Ok(());
    }

    store::archive_session(&conn, session_id, &current_timestamp())?;
    println!("archived session");
    println!(
        "Summon it later with `coven summon SESSION_ID` (replace SESSION_ID with one from `coven sessions --all`)."
    );
    Ok(())
}

fn summon_session_command(session_id: &str) -> Result<()> {
    summon_only_command(session_id)?;
    attach_session(session_id)
}

/// Un-archive a session if needed, without attaching. Returns the session
/// record so callers (Cast's attach dispatcher) can decide what to do next.
/// Pulled out of `summon_session_command` so the Cast TUI path can summon
/// then re-enter through Cast's follower instead of the legacy attach loop.
pub(crate) fn summon_only_command(session_id: &str) -> Result<store::SessionRecord> {
    let store_path = coven_store_path()?;
    let conn = store::open_store(&store_path)?;
    let session = resolve_session_ref(&conn, session_id)?;
    let session_id = session.id.clone();

    if session.archived_at.is_some() {
        store::summon_session(&conn, &session_id, &current_timestamp())?;
        eprintln!("summoned session from the archive");
        let Some(session) = store::get_session(&conn, &session_id)? else {
            anyhow::bail!(
                "session `{session_id}` not found; run `coven sessions --all` to list session ids"
            );
        };
        return Ok(session);
    }

    Ok(session)
}

fn sacrifice_session_command(session_id: &str, yes: bool) -> Result<()> {
    let store_path = coven_store_path()?;
    let conn = store::open_store(&store_path)?;
    // Resolve before asking for confirmation so a typo'd id fails immediately
    // instead of after the user has already agreed to a permanent delete.
    let session = resolve_session_ref(&conn, session_id)?;
    let session_id = session.id.as_str();
    if session.status == RUNNING_SESSION_STATUS {
        anyhow::bail!(
            "session `{session_id}` is still running; do not sacrifice live work — kill it first with `coven kill {session_id}` ({STALE_RUNNING_HINT})"
        );
    }
    store::ensure_session_sacrificable(&conn, session_id)?;
    confirm_sacrifice(session_id, yes)?;

    store::sacrifice_session(&conn, session_id)?;
    println!("sacrificed session; its event log was permanently deleted");
    Ok(())
}

fn confirm_sacrifice(session_id: &str, yes: bool) -> Result<()> {
    if yes {
        Ok(())
    } else {
        anyhow::bail!(
            "sacrifice permanently deletes eligible non-running session `{session_id}` and its events; adopted or reserved sessions are retained; rerun with --yes to confirm"
        )
    }
}

/// Kill a running session's harness process through the daemon (which owns
/// the PTY), then let the daemon record the `killed` status and kill event.
/// Store-only verbs like archive/sacrifice can't do this: killing needs the
/// live runtime.
/// `coven dispatch release`: the owner's way out of a hold that will never
/// settle (#2095). The daemon has no process to ask about an orphaned
/// session, so only the owner can say its project root is free.
fn release_dispatch_command(coven_home: &Path, session_ref: &str) -> Result<()> {
    let conn = store::open_store(&coven_home.join(STORE_FILE_NAME))?;
    let session = resolve_session_ref(&conn, session_ref)?;
    match dispatch::release(&conn, &session.id, &current_timestamp())? {
        dispatch::Release::Released => println!(
            "released {} held by dispatched session {}",
            session.project_root, session.id
        ),
        dispatch::Release::AlreadyReleased => println!(
            "dispatched session {} was already released; {} is not held by it",
            session.id, session.project_root
        ),
        dispatch::Release::NotHolding => println!(
            "dispatched session {} is {} and no longer holds {}",
            session.id, session.status, session.project_root
        ),
    }
    Ok(())
}

fn kill_session_command(session_id: &str) -> Result<()> {
    let home = coven_home_dir()?;
    let conn = store::open_store(&home.join(STORE_FILE_NAME))?;
    let session = resolve_session_ref(&conn, session_id)?;
    let session_id = session.id.as_str();
    if session.status != RUNNING_SESSION_STATUS {
        anyhow::bail!(
            "session `{session_id}` is not running (status: {}); only running sessions can be killed",
            session.status
        );
    }

    post_session_kill(&home, session_id)?;
    println!("killed session");
    println!(
        "Its event log is kept; archive it with `coven archive <session-id>` once you are done with it."
    );
    Ok(())
}

#[cfg(unix)]
fn post_session_kill(coven_home: &Path, session_id: &str) -> Result<()> {
    let status = post_daemon_request(coven_home, &format!("/sessions/{session_id}/kill"), "{}")
        .with_context(|| format!("failed to reach the Coven daemon; {}", STALE_RUNNING_HINT))?;
    match status {
        200..=299 => Ok(()),
        // The store said running but the daemon has no live process: the
        // status is stale (process died externally, or the daemon restarted
        // without recovering it).
        409 => anyhow::bail!(
            "the daemon has no live process for session `{session_id}`; {}",
            STALE_RUNNING_HINT
        ),
        status => anyhow::bail!(
            "Coven daemon rejected the kill with HTTP {status}; check `coven daemon status` and `coven sessions` for session state"
        ),
    }
}

#[cfg(windows)]
fn post_session_kill(coven_home: &Path, session_id: &str) -> Result<()> {
    use coven_client::{ClientError, DaemonClient, DaemonEndpoint, WriteEndpoint};

    let endpoint = DaemonEndpoint::discover(coven_home)
        .context("cannot find the local Coven daemon. Check `coven daemon status`")?;
    // The typed client binds the write to the peer that answered health.
    // Never replay a kill when the reply is missing.
    let action = WriteEndpoint::SessionKill {
        session_id: session_id.to_owned(),
    };
    match DaemonClient::new(endpoint).post_empty(action, &serde_json::json!({})) {
        Ok(()) => Ok(()),
        Err(ClientError::Daemon { status: 409, error }) if error.code == "session_not_live" => {
            anyhow::bail!("the daemon has no live process for session `{session_id}`; {STALE_RUNNING_HINT}")
        }
        Err(error) => Err(error).context(
            "could not confirm the kill. Check `coven daemon status` and `coven sessions` before retrying",
        ),
    }
}

#[cfg(not(any(unix, windows)))]
fn post_session_kill(_coven_home: &Path, _session_id: &str) -> Result<()> {
    anyhow::bail!("`coven kill` requires Unix or Windows")
}

fn attach_session(session_id: &str) -> Result<()> {
    let home = coven_home_dir()?;
    let store_path = home.join(STORE_FILE_NAME);
    let conn = store::open_store(&store_path)?;
    let session = resolve_session_ref(&conn, session_id)?;
    let session_id = session.id.as_str();
    let session_id_redacted = {
        let chars: Vec<char> = session_id.chars().collect();
        if chars.len() <= 8 {
            "<redacted>".to_string()
        } else {
            let prefix: String = chars[..4].iter().collect();
            let suffix: String = chars[chars.len() - 4..].iter().collect();
            format!("{prefix}…{suffix}")
        }
    };

    eprintln!(
        "attached to session {} ({}, \"{}\", status: {})",
        session_id_redacted, session.harness, session.title, session.status
    );
    if session.status == RUNNING_SESSION_STATUS {
        eprintln!("following live output; Ctrl+C detaches (the session keeps running)");
    } else {
        eprintln!(
            "session is not running; replaying its recorded output (resume it with `coven run {} --continue {}`)",
            session.harness, session_id_redacted
        );
    }

    if session.external {
        eprintln!(
            "interactive engine session — attach shows the recorded ledger, not the live terminal."
        );
    } else {
        maybe_spawn_input_forwarder(home.clone(), session_id.to_string());
    }

    let mut seen = HashSet::new();
    loop {
        let events = store::list_events(&conn, session_id)?;
        for event in printable_new_events(&events, &mut seen) {
            print!("{event}");
            io::stdout()
                .flush()
                .context("failed to flush session output")?;
        }

        let status = store::get_session(&conn, session_id)?
            .map(|session| session.status)
            .unwrap_or_else(|| "missing".to_string());
        if status != RUNNING_SESSION_STATUS {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }

    Ok(())
}

fn printable_new_events(events: &[store::EventRecord], seen: &mut HashSet<String>) -> Vec<String> {
    events
        .iter()
        .filter(|event| seen.insert(event.id.clone()))
        .filter_map(printable_event_text)
        .collect()
}

fn printable_event_text(event: &store::EventRecord) -> Option<String> {
    match event.kind.as_str() {
        "output" => serde_json::from_str::<serde_json::Value>(&event.payload_json)
            .ok()?
            .get("data")?
            .as_str()
            .map(ToOwned::to_owned),
        "exit" => {
            let payload = serde_json::from_str::<serde_json::Value>(&event.payload_json).ok()?;
            let status = payload.get("status")?.as_str()?;
            let exit_code = payload
                .get("exitCode")
                .and_then(serde_json::Value::as_i64)
                .map(|code| format!(" (exit code {code})"))
                .unwrap_or_default();
            Some(format!("\n[coven session {status}{exit_code}]\n"))
        }
        _ => None,
    }
}

fn maybe_spawn_input_forwarder(coven_home: PathBuf, session_id: String) {
    if !io::stdin().is_terminal() {
        return;
    }

    thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            let Ok(mut line) = line else {
                break;
            };
            line.push('\n');
            let _ = send_session_input(&coven_home, &session_id, &line);
        }
    });
}

#[cfg(unix)]
fn send_session_input(coven_home: &Path, session_id: &str, data: &str) -> Result<()> {
    let body = serde_json::json!({ "data": data }).to_string();
    let status = post_daemon_request(coven_home, &format!("/sessions/{session_id}/input"), &body)?;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        anyhow::bail!(
            "Coven daemon rejected input with HTTP {status}; check `coven daemon status` and `coven sessions` for session state"
        )
    }
}

#[cfg(not(unix))]
fn send_session_input(_coven_home: &Path, _session_id: &str, _data: &str) -> Result<()> {
    anyhow::bail!("Coven attach input forwarding is only implemented on Unix-like systems for now")
}

/// POST a JSON body to the daemon's Unix-socket HTTP API and return the
/// response status code. Callers map status codes to their own error copy.
#[cfg(unix)]
fn post_daemon_request(coven_home: &Path, path: &str, body: &str) -> Result<u16> {
    use std::os::unix::net::UnixStream;

    let socket = daemon::daemon_socket_path(coven_home);
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: coven\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let mut stream = UnixStream::connect(&socket).with_context(|| {
        format!(
            "failed to connect to Coven daemon socket {}",
            socket.display()
        )
    })?;
    stream
        .write_all(request.as_bytes())
        .context("failed to write Coven daemon request")?;
    daemon::finish_daemon_request(&stream).context("failed to finish Coven daemon request")?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .context("failed to read Coven daemon response")?;
    parse_http_status(&response)
}

#[cfg(unix)]
fn parse_http_status(response: &str) -> Result<u16> {
    response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .context("invalid Coven daemon response")
}

fn joined_prompt(prompt_args: &[String]) -> Result<String> {
    let prompt = prompt_args.join(" ");
    let prompt = prompt.trim();
    if prompt.is_empty() {
        anyhow::bail!(
            "prompt must not be empty; quote a task string, e.g. `coven run codex \"fix the failing tests\"`"
        );
    }
    Ok(prompt.to_string())
}

pub(crate) fn current_timestamp() -> String {
    UtcTime::now().nanos_z()
}

fn session_title(title: Option<&str>, prompt: &str) -> String {
    title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| first_chars(prompt, DEFAULT_TITLE_CHARS))
}

fn first_chars(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

fn coven_store_path() -> Result<PathBuf> {
    let home = coven_home_dir()?;
    daemon::ensure_private_coven_home(&home)?;
    Ok(home.join(STORE_FILE_NAME))
}

/// Locates an existing store without creating the Coven home. An existing
/// home gets the same no-symlink, owner-only guard the daemon applies to it,
/// and the store file itself is validated without following symlinks.
fn coven_store_path_if_exists() -> Result<Option<PathBuf>> {
    let home = coven_home_dir()?;
    match std::fs::symlink_metadata(&home) {
        Ok(_) => daemon::ensure_private_coven_home(&home)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to inspect Coven home {}", home.display()))
        }
    }
    let store_path = home.join(STORE_FILE_NAME);
    Ok(store::existing_store_file_present(&store_path)?.then_some(store_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::cast::{
        build_plan, parse_spell, CastHarness, CastIntent, CastRisk, CastStepKind, SafetyDecision,
    };
    use crate::tui::is_key_press;
    use crate::tui::sessions::{
        format_session_line, render_session_browser_frame_plain, render_sessions_json,
        session_browser_action_row_to_index, session_browser_actions,
        session_browser_session_row_to_index, sessions_command_mode, PlainSessionColumnWidths,
        SessionsCommandMode, SESSION_BROWSER_FIRST_SESSION_ROW,
    };
    use crate::tui::shell::{
        cast_non_interactive_frame_for_test, magical_tui_inner_width_for_columns,
        magical_tui_items, move_magical_tui_selection, parse_magical_tui_input,
        render_magical_tui_frame_for_raw_terminal, render_magical_tui_frame_plain,
        render_magical_tui_frame_plain_with_input, render_magical_tui_frame_plain_with_width,
        MagicalTuiMove, MagicalTuiRequest, MAGICAL_TUI_MAX_INNER_WIDTH,
    };
    use crossterm::event::KeyEventKind;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn tui_launcher_and_session_browser_are_owned_by_tui_modules() {
        let shell_frame = tui::shell::render_frame_plain_for_test(0);
        assert!(shell_frame.contains("Cast"));

        let sessions = [test_session_record(
            "session-alpha-1234567890",
            "completed",
            "codex",
            "Fix the failing tests before demo",
            None,
        )];
        let browser_frame = tui::sessions::render_browser_frame_plain_for_test(&sessions, 0, 0);
        assert!(browser_frame.contains("Session browser"));
    }

    #[test]
    fn near_miss_subcommand_catches_common_typos() {
        assert_eq!(near_miss_subcommand("sesions").as_deref(), Some("sessions"));
        assert_eq!(near_miss_subcommand("sessons").as_deref(), Some("sessions"));
        assert_eq!(near_miss_subcommand("docter").as_deref(), Some("doctor"));
        assert_eq!(near_miss_subcommand("attch").as_deref(), Some("attach"));
    }

    #[test]
    fn near_miss_subcommand_catches_observability_command_typos() {
        assert_eq!(near_miss_subcommand("stauts").as_deref(), Some("status"));
        assert_eq!(
            near_miss_subcommand("familars").as_deref(),
            Some("familiars")
        );
        assert_eq!(near_miss_subcommand("skils").as_deref(), Some("skills"));
        assert_eq!(
            near_miss_subcommand("overveiw").as_deref(),
            Some("overview")
        );
    }

    #[test]
    fn cli_parses_observability_commands() {
        assert!(matches!(
            Cli::parse_from(["coven", "status"]).command,
            Some(Command::Status { json: false })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "overview", "--json"]).command,
            Some(Command::Status { json: true })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "familiars"]).command,
            Some(Command::Familiars {
                command: None,
                id: None,
                json: false
            })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "familiars", "nova", "--json"]).command,
            Some(Command::Familiars {
                command: None,
                id: Some(_),
                json: true
            })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "skills", "--json"]).command,
            Some(Command::Skills { json: true })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "memory"]).command,
            Some(Command::Memory {
                command: None,
                json: false
            })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "memory", "--json"]).command,
            Some(Command::Memory {
                command: None,
                json: true
            })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "memory", "open"]).command,
            Some(Command::Memory {
                command: Some(MemoryCommand::Open),
                json: false
            })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "research"]).command,
            Some(Command::Research { json: false })
        ));
        match Cli::parse_from(["coven", "calls", "call-1", "--json"]).command {
            Some(Command::Calls { id, json, .. }) => {
                assert_eq!(id.as_deref(), Some("call-1"));
                assert!(json);
            }
            other => panic!("expected calls command, got {other:?}"),
        }
        match Cli::parse_from(["coven", "calls", "--session", "s-1", "--familiar", "sage"]).command
        {
            Some(Command::Calls {
                id,
                session,
                familiar,
                json,
            }) => {
                assert_eq!(id, None);
                assert_eq!(session.as_deref(), Some("s-1"));
                assert_eq!(familiar.as_deref(), Some("sage"));
                assert!(!json);
            }
            other => panic!("expected calls command, got {other:?}"),
        }
        // A filter narrows the list; it has no meaning beside one call id.
        for filter in ["--session", "--familiar"] {
            assert!(
                Cli::try_parse_from(["coven", "calls", "call-1", filter, "x"]).is_err(),
                "`coven calls <id> {filter}` must be refused"
            );
        }
        assert!(matches!(
            Cli::parse_from(["coven", "doctor"]).command,
            Some(Command::Doctor {
                json: false,
                compatibility: false
            })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "bootstrap"]).command,
            Some(Command::Bootstrap { json: false })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "bootstrap", "--json"]).command,
            Some(Command::Bootstrap { json: true })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "run", "coven-code", "--no-cache", "hi"]).command,
            Some(Command::Run { no_cache: true, .. })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "doctor", "--json"]).command,
            Some(Command::Doctor {
                json: true,
                compatibility: false
            })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "config", "paths", "--json"]).command,
            Some(Command::Config {
                command: ConfigCommand::Paths { json: true }
            })
        ));
    }

    #[test]
    fn maintenance_participant_env_is_optional_and_strict() {
        assert_eq!(maintenance_participant_from_value(None).unwrap(), None);
        assert!(maintenance_participant_from_value(Some("not-json")).is_err());

        let blank = maintenance_participant_from_value(Some(r#"{"id":"","generation":"g"}"#));
        assert!(blank.is_err());

        let participant =
            maintenance_participant_from_value(Some(r#"{"id":"writer-1","generation":"gen-1"}"#))
                .unwrap()
                .expect("participant should parse");
        assert_eq!(participant.id, "writer-1");
        assert_eq!(participant.generation, "gen-1");
    }

    #[test]
    fn maintenance_participant_env_helper_is_fail_closed() {
        assert_eq!(
            maintenance_participant_from_env_value(Err(VarError::NotPresent)).unwrap(),
            None
        );
        assert!(maintenance_participant_from_env_value(Ok("not-json".into())).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn maintenance_participant_env_helper_rejects_non_utf8() {
        let invalid = OsString::from_vec(vec![0x66, 0x6f, 0x80, 0x6f]);
        let error = maintenance_participant_from_env_value(Err(VarError::NotUnicode(invalid)))
            .expect_err("non-UTF-8 participant env must be rejected");
        assert!(error
            .to_string()
            .contains("COVEN_MAINTENANCE_PARTICIPANT must be valid UTF-8"));
    }

    #[test]
    fn maintenance_participant_is_added_only_when_a_writer_exists() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let gate = maintenance_gate::MaintenanceGate::at_for_test(temp.path().to_path_buf());
        let writer = gate.acquire_writer("session-self", "session")?;
        let mut command =
            pty_runner::HarnessCommand::fixture("echo", Vec::new(), temp.path().to_path_buf());

        apply_maintenance_participant(&mut command, Some(&writer))?;

        let capability = command
            .environment_override_for_test(maintenance_gate::MAINTENANCE_PARTICIPANT_ENV)
            .expect("writer should add maintenance participant override");
        assert_eq!(
            maintenance_gate::WriterParticipant::decode(capability)?,
            *writer.participant()
        );

        let mut command_without_writer =
            pty_runner::HarnessCommand::fixture("echo", Vec::new(), temp.path().to_path_buf());
        apply_maintenance_participant(&mut command_without_writer, None)?;
        assert_eq!(
            command_without_writer
                .environment_override_for_test(maintenance_gate::MAINTENANCE_PARTICIPANT_ENV),
            None
        );
        Ok(())
    }

    #[test]
    fn cli_parses_guarded_reset_commands() {
        let parsed = Cli::parse_from([
            "coven",
            "reset",
            "--feature",
            "familiars",
            "--feature",
            "projects",
            "--json",
        ]);
        match parsed.command {
            Some(Command::Reset {
                feature,
                all,
                list_features,
                apply,
                dry_run,
                json,
            }) => {
                assert_eq!(feature, ["familiars", "projects"]);
                assert!(!all && !list_features && !apply && !dry_run && json);
            }
            other => panic!("expected reset command, got {other:?}"),
        }
        assert!(matches!(
            Cli::parse_from(["coven", "reset", "--all", "--apply"]).command,
            Some(Command::Reset {
                all: true,
                apply: true,
                ..
            })
        ));
        assert!(Cli::try_parse_from(["coven", "reset", "--apply", "--dry-run"]).is_err());
    }

    #[test]
    fn automations_events_parses_a_page_request_and_refuses_bad_arguments() {
        let events = |args: &[&str]| {
            Cli::try_parse_from(["coven", "automations", "events"].iter().chain(args))
                .and_then(Cli::validate)
                .map(|_| ())
                .map_err(|error| error.kind())
        };
        assert_eq!(events(&[]), Ok(()));
        for args in [
            &["--id", "all"][..],
            &["--stream", "feed", "--id", "all"],
            &["--stream", "automation"],
            &["--stream", "occurrence"],
            &["--stream", "run"],
            &["--stream", "run", "--id", "a\rb"],
        ] {
            assert!(events(args).is_err(), "{args:?}");
        }
        assert_eq!(
            events(&["--stream", "run", "--id", "run-1", "--after", "7", "--limit", "1000"]),
            Ok(())
        );
        assert_eq!(
            events(&["--from", "2026-09-01T09:00:00Z", "--limit", "1", "--json"]),
            Ok(())
        );
        assert_eq!(
            events(&["--after", "7", "--from", "2026-09-01T09:00:00Z"]),
            Err(clap::error::ErrorKind::ArgumentConflict)
        );
        for args in [
            ["--limit", "0"],
            ["--limit", "1001"],
            ["--after", "9007199254740992"],
        ] {
            assert_eq!(
                events(&args),
                Err(clap::error::ErrorKind::ValueValidation),
                "{args:?}"
            );
        }
        assert_eq!(
            events(&["--stream", "private"]),
            Err(clap::error::ErrorKind::InvalidValue)
        );
        let help = <Cli as clap::CommandFactory>::command()
            .find_subcommand_mut("automations")
            .unwrap()
            .render_help()
            .to_string();
        assert!(help.contains("  events "), "{help}");
    }

    #[test]
    fn memory_open_rejects_list_flags_but_keeps_global_color_placements() {
        let error = Cli::try_parse_from(["coven", "memory", "--json", "open"])
            .and_then(Cli::validate)
            .expect_err("memory open must reject parent list-only --json");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);

        let error = Cli::try_parse_from(["coven", "memory", "open", "--json"])
            .expect_err("memory open must reject trailing list-only --json");
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);

        for args in [
            vec!["coven", "--color=never", "memory", "open"],
            vec!["coven", "memory", "--color=never", "open"],
            vec!["coven", "memory", "open", "--color=never"],
        ] {
            assert!(matches!(
                Cli::try_parse_from(args)
                    .and_then(Cli::validate)
                    .expect("global --color remains valid around memory open")
                    .command,
                Some(Command::Memory {
                    command: Some(MemoryCommand::Open),
                    json: false
                })
            ));
        }
    }

    #[test]
    fn memory_import_cli_parses_preview_apply_openclaw_and_json() {
        for (args, expect_apply, expect_json) in [
            (
                vec!["coven", "memory", "import", "--familiar", "sage"],
                false,
                false,
            ),
            (
                vec!["coven", "memory", "import", "--familiar", "sage", "--apply"],
                true,
                false,
            ),
            (
                vec!["coven", "memory", "import", "--familiar", "sage", "--json"],
                false,
                true,
            ),
        ] {
            match Cli::try_parse_from(args)
                .and_then(Cli::validate)
                .expect("native import must parse")
                .command
            {
                Some(Command::Memory {
                    command:
                        Some(MemoryCommand::Import {
                            familiar,
                            source,
                            openclaw_root,
                            apply,
                            json,
                        }),
                    json: parent_json,
                }) => {
                    assert_eq!(familiar, "sage");
                    assert_eq!(source, MemoryImportSourceArg::Native);
                    assert_eq!(openclaw_root, None);
                    assert_eq!(apply, expect_apply);
                    assert_eq!(json, expect_json);
                    assert!(!parent_json);
                }
                other => panic!("expected native import, got {other:?}"),
            }
        }

        let root = PathBuf::from("fixtures/openclaw");
        match Cli::try_parse_from([
            "coven",
            "memory",
            "import",
            "--familiar",
            "sage",
            "--source",
            "openclaw",
            "--openclaw-root",
            root.to_str().expect("test path must be UTF-8"),
        ])
        .and_then(Cli::validate)
        .expect("OpenClaw preview import must parse")
        .command
        {
            Some(Command::Memory {
                command:
                    Some(MemoryCommand::Import {
                        familiar,
                        source,
                        openclaw_root,
                        apply,
                        json,
                    }),
                json: parent_json,
            }) => {
                assert_eq!(familiar, "sage");
                assert_eq!(source, MemoryImportSourceArg::Openclaw);
                assert_eq!(openclaw_root.as_deref(), Some(root.as_path()));
                assert!(!apply);
                assert!(!json);
                assert!(!parent_json);
            }
            other => panic!("expected OpenClaw preview import, got {other:?}"),
        }
    }

    #[test]
    fn memory_import_cli_parses_restore_and_nested_json() {
        for (args, expect_json) in [
            (
                vec![
                    "coven",
                    "memory",
                    "restore",
                    "--familiar",
                    "sage",
                    "--bundle",
                    "bundle-1",
                ],
                false,
            ),
            (
                vec![
                    "coven",
                    "memory",
                    "restore",
                    "--familiar",
                    "sage",
                    "--bundle",
                    "bundle-1",
                    "--json",
                ],
                true,
            ),
        ] {
            match Cli::try_parse_from(args)
                .and_then(Cli::validate)
                .expect("restore must parse")
                .command
            {
                Some(Command::Memory {
                    command:
                        Some(MemoryCommand::Restore {
                            familiar,
                            bundle,
                            json,
                        }),
                    json: parent_json,
                }) => {
                    assert_eq!(familiar, "sage");
                    assert_eq!(bundle, "bundle-1");
                    assert_eq!(json, expect_json);
                    assert!(!parent_json);
                }
                other => panic!("expected restore command, got {other:?}"),
            }
        }
    }

    #[test]
    fn memory_import_cli_rejects_invalid_source_roots_and_parent_json() {
        for args in [
            vec![
                "coven",
                "memory",
                "import",
                "--familiar",
                "sage",
                "--source",
                "native",
                "--openclaw-root",
                "fixtures/openclaw",
            ],
            vec![
                "coven",
                "memory",
                "import",
                "--familiar",
                "sage",
                "--source",
                "openclaw",
            ],
        ] {
            assert!(
                Cli::try_parse_from(args).and_then(Cli::validate).is_err(),
                "invalid source/root combination must be rejected"
            );
        }

        let error =
            Cli::try_parse_from(["coven", "memory", "--json", "import", "--familiar", "sage"])
                .and_then(Cli::validate)
                .expect_err("parent list-only JSON must conflict with import");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);

        for args in [
            vec!["coven", "memory", "import", "--familiar", ""],
            vec![
                "coven",
                "memory",
                "restore",
                "--familiar",
                "sage",
                "--bundle",
                "",
            ],
        ] {
            assert!(
                Cli::try_parse_from(args).and_then(Cli::validate).is_err(),
                "familiar and bundle values must be nonempty"
            );
        }
    }

    #[test]
    fn memory_import_cli_preserves_existing_memory_parses() {
        for args in [
            vec!["coven", "memory"],
            vec!["coven", "memory", "--json"],
            vec!["coven", "memory", "open"],
            vec!["coven", "memory", "mobile", "status"],
        ] {
            Cli::try_parse_from(args)
                .and_then(Cli::validate)
                .expect("existing memory command must remain valid");
        }
    }

    #[test]
    fn memory_mobile_cli_parses_required_commands() {
        for args in [
            vec![
                "coven",
                "memory",
                "mobile",
                "enable",
                "--bind",
                "192.168.1.10:7443",
                "--endpoint",
                "https://192.168.1.10:7443",
            ],
            vec!["coven", "memory", "mobile", "disable"],
            vec!["coven", "memory", "mobile", "status", "--json"],
            vec!["coven", "memory", "mobile", "pair"],
            vec!["coven", "memory", "mobile", "devices", "--json"],
            vec![
                "coven",
                "memory",
                "mobile",
                "devices",
                "revoke",
                "00000000-0000-0000-0000-000000000001",
            ],
        ] {
            Cli::try_parse_from(args)
                .and_then(Cli::validate)
                .expect("required memory mobile command must parse");
        }

        for args in [
            vec!["coven", "memory", "mobile", "disable", "--forget-devices"],
            vec![
                "coven",
                "memory",
                "mobile",
                "disable",
                "--confirm-forget-devices",
            ],
        ] {
            assert!(
                Cli::try_parse_from(args).is_err(),
                "device erasure must require both confirmation flags"
            );
        }
    }

    #[test]
    fn device_cli_parses_management_grant_and_rotation_commands() {
        for args in [
            vec!["coven", "device", "list"],
            vec!["coven", "device", "list", "--json"],
            vec!["coven", "device", "inspect", "Val's iPhone", "--json"],
            vec![
                "coven",
                "device",
                "rename",
                "00000000-0000-0000-0000-000000000001",
                "Travel phone",
            ],
            vec![
                "coven",
                "device",
                "revoke",
                "Val's iPhone",
                "--reason",
                "suspected-compromise",
            ],
            vec![
                "coven",
                "device",
                "grant",
                "reissue",
                "Val's iPhone",
                "--scope",
                "memory-read,session-metadata-read,conversation-read,message-send,tool-invocation-request,tool-execution-approve,secrets-read,familiar-memory-admin,device-admin,identity-admin,memory-export,identity-export",
                "--minimum-assurance",
                "fresh-biometric",
                "--require-fresh-user-verification-for",
                "tool-execution-approve,secrets-read",
                "--expires-in-days",
                "30",
                "--direct-only",
            ],
            vec![
                "coven",
                "device",
                "rotate",
                "Old phone",
                "Replacement phone",
            ],
        ] {
            let parsed = Cli::try_parse_from(args)
                .and_then(Cli::validate)
                .expect("top-level device command must parse");
            assert!(
                format!("{:?}", parsed.command).starts_with("Some(Device"),
                "device syntax must resolve to the device command, not a free-text prompt"
            );
        }
    }

    #[test]
    fn device_cli_rejects_invalid_grant_and_revocation_arguments() {
        for args in [
            vec![
                "coven",
                "device",
                "revoke",
                "phone",
                "--reason",
                "stolen-ish",
            ],
            vec![
                "coven",
                "device",
                "grant",
                "reissue",
                "phone",
                "--scope",
                "unknown-scope",
                "--expires-in-days",
                "30",
            ],
            vec![
                "coven",
                "device",
                "grant",
                "reissue",
                "phone",
                "--scope",
                "memory-read",
            ],
            vec![
                "coven",
                "device",
                "grant",
                "reissue",
                "phone",
                "--scope",
                "memory-read",
                "--expires-in-days",
                "0",
            ],
            vec![
                "coven",
                "device",
                "grant",
                "reissue",
                "phone",
                "--scope",
                "memory-read",
                "--expires-in-days",
                "366",
            ],
        ] {
            assert!(
                Cli::try_parse_from(args).and_then(Cli::validate).is_err(),
                "invalid top-level device command must fail closed"
            );
        }
    }

    #[test]
    fn device_cli_scope_normalization_sorts_and_rejects_duplicates() {
        assert_eq!(
            canonical_device_scopes(vec![
                DeviceScopeArg::ToolExecutionApprove,
                DeviceScopeArg::MemoryRead,
                DeviceScopeArg::SessionMetadataRead,
            ])
            .unwrap(),
            vec![
                mobile_memory::grant::DeviceScope::MemoryRead,
                mobile_memory::grant::DeviceScope::SessionMetadataRead,
                mobile_memory::grant::DeviceScope::ToolExecutionApprove,
            ]
        );
        assert!(canonical_device_scopes(vec![
            DeviceScopeArg::MemoryRead,
            DeviceScopeArg::MemoryRead,
        ])
        .is_err());
    }

    #[test]
    fn device_cli_help_discloses_management_and_grant_lifecycle() {
        let mut command = Cli::command();
        let device = command
            .find_subcommand_mut("device")
            .expect("top-level device command must be present");
        let help = device.render_long_help().to_string();
        for expected in ["list", "inspect", "rename", "revoke", "grant", "rotate"] {
            assert!(help.contains(expected), "device help omitted {expected}");
        }
        let grant = device
            .find_subcommand_mut("grant")
            .expect("device grant command must be present");
        assert!(grant.render_long_help().to_string().contains("reissue"));
    }

    #[test]
    fn cli_parses_hub_subcommands() {
        assert!(matches!(
            Cli::parse_from(["coven", "hub", "status"]).command,
            Some(Command::Hub {
                command: HubCommand::Status { json: false }
            })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "hub", "nodes", "--json"]).command,
            Some(Command::Hub {
                command: HubCommand::Nodes {
                    id: None,
                    json: true
                }
            })
        ));
        match Cli::parse_from(["coven", "hub", "nodes", "node_a"]).command {
            Some(Command::Hub {
                command: HubCommand::Nodes { id, json },
            }) => {
                assert_eq!(id.as_deref(), Some("node_a"));
                assert!(!json);
            }
            other => panic!("expected hub nodes detail command, got {other:?}"),
        }
        match Cli::parse_from(["coven", "hub", "jobs", "--state", "queued"]).command {
            Some(Command::Hub {
                command: HubCommand::Jobs { id, state, json },
            }) => {
                assert_eq!(id, None);
                assert_eq!(state.as_deref(), Some("queued"));
                assert!(!json);
            }
            other => panic!("expected hub jobs command, got {other:?}"),
        }
        match Cli::parse_from(["coven", "hub", "jobs", "job-1", "--json"]).command {
            Some(Command::Hub {
                command: HubCommand::Jobs { id, state, json },
            }) => {
                assert_eq!(id.as_deref(), Some("job-1"));
                assert_eq!(state, None);
                assert!(json);
            }
            other => panic!("expected hub jobs detail command, got {other:?}"),
        }
        match Cli::parse_from(["coven", "hub", "dispatch", "job-1"]).command {
            Some(Command::Hub {
                command: HubCommand::Dispatch { job_id, json },
            }) => {
                assert_eq!(job_id, "job-1");
                assert!(!json);
            }
            other => panic!("expected hub dispatch command, got {other:?}"),
        }
        assert!(matches!(
            Cli::parse_from(["coven", "hub", "routing"]).command,
            Some(Command::Hub {
                command: HubCommand::Routing { json: false }
            })
        ));
    }

    #[test]
    fn cli_parses_scheduler_subcommands() {
        match Cli::parse_from(["coven", "scheduler", "decision", "sched_1", "--json"]).command {
            Some(Command::Scheduler {
                command: SchedulerCommand::Decision { id, json },
            }) => {
                assert_eq!(id, "sched_1");
                assert!(json);
            }
            other => panic!("expected scheduler decision command, got {other:?}"),
        }
        match Cli::parse_from(["coven", "scheduler", "loop", "loop-gpu"]).command {
            Some(Command::Scheduler {
                command: SchedulerCommand::Loop { loop_id, json },
            }) => {
                assert_eq!(loop_id, "loop-gpu");
                assert!(!json);
            }
            other => panic!("expected scheduler loop command, got {other:?}"),
        }
        assert!(Cli::try_parse_from(["coven", "scheduler", "decision"]).is_err());
    }

    #[test]
    fn the_runtime_authority_commands_parse_but_stay_hidden() {
        assert!(matches!(
            Cli::parse_from(["coven", "automations", "api-key", "set"]).command,
            Some(Command::Automations {
                command: AutomationsCommand::ApiKey {
                    command: ApiKeyCommand::Set
                }
            })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "automations", "api-key", "status", "--json"]).command,
            Some(Command::Automations {
                command: AutomationsCommand::ApiKey {
                    command: ApiKeyCommand::Status { json: true }
                }
            })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "automations", "scoped-read-relay"]).command,
            Some(Command::Automations {
                command: AutomationsCommand::ScopedReadRelay
            })
        ));
        let mut command = Cli::command();
        let automations = command
            .find_subcommand_mut("automations")
            .expect("automations")
            .render_long_help()
            .to_string();
        assert!(!automations.contains("api-key"), "{automations}");
        assert!(!automations.contains("scoped-read-relay"), "{automations}");
    }

    #[test]
    fn automations_reconcile_parses_and_runs_only_as_a_dry_run() {
        for (args, dry_run) in [
            (&["coven", "automations", "reconcile", "run-1"][..], false),
            (
                &[
                    "coven",
                    "automations",
                    "reconcile",
                    "run-1",
                    "--dry-run",
                    "--json",
                ][..],
                true,
            ),
        ] {
            let Some(Command::Automations {
                command:
                    AutomationsCommand::Reconcile {
                        run_id,
                        dry_run: parsed,
                        ..
                    },
            }) = Cli::parse_from(args).command
            else {
                panic!("{args:?} did not parse as reconcile");
            };
            assert_eq!((run_id.as_str(), parsed), ("run-1", dry_run));
        }
        let error = run_automations_command(AutomationsCommand::Reconcile {
            run_id: "run-1".to_owned(),
            dry_run: false,
            json: true,
        })
        .unwrap_err();
        assert!(error.to_string().contains("--dry-run"), "{error}");
    }

    #[test]
    fn cli_parses_automations_conformance_target_commands() {
        assert!(matches!(
            Cli::parse_from(["coven", "automations", "conformance", "capability"]).command,
            Some(Command::Automations {
                command: AutomationsCommand::Conformance {
                    command: AutomationsConformanceCommand::Capability
                }
            })
        ));
        assert!(matches!(
            Cli::parse_from(["coven", "automations", "conformance", "evaluate"]).command,
            Some(Command::Automations {
                command: AutomationsCommand::Conformance {
                    command: AutomationsConformanceCommand::Evaluate
                }
            })
        ));
        assert!(matches!(
            Cli::parse_from([
                "coven",
                "automations",
                "conformance",
                "scheduler-leadership-probe",
                "--home",
                "/tmp/coven-automations-leadership-fixture",
                "--at",
                "2026-09-03T12:00:01.000Z"
            ])
            .command,
            Some(Command::Automations {
                command: AutomationsCommand::Conformance {
                    command: AutomationsConformanceCommand::SchedulerLeadershipProbe { .. }
                }
            })
        ));
    }

    #[test]
    fn conformance_request_reader_rejects_oversized_input() {
        let input = vec![b'x'; MAX_CONFORMANCE_REQUEST_BYTES + 1];

        assert_eq!(
            read_conformance_request(input.as_slice())
                .unwrap_err()
                .to_string(),
            "conformance request is invalid"
        );
    }

    #[test]
    fn conformance_request_reader_accepts_bounded_input() {
        assert_eq!(
            read_conformance_request(br#"{"suite_id":"capability-negotiation"}"#.as_slice())
                .unwrap(),
            r#"{"suite_id":"capability-negotiation"}"#
        );
    }

    #[test]
    fn conformance_request_reader_rejects_invalid_utf8() {
        assert_eq!(
            read_conformance_request([0xff].as_slice())
                .unwrap_err()
                .to_string(),
            "conformance request is invalid"
        );
    }

    #[test]
    fn cli_parses_travel_state_command() {
        match Cli::parse_from([
            "coven",
            "travel",
            "state",
            "--client",
            "laptop-1",
            "--profile",
            "travel_1",
        ])
        .command
        {
            Some(Command::Travel {
                command:
                    TravelCommand::State {
                        client,
                        profile,
                        json,
                    },
            }) => {
                assert_eq!(client, "laptop-1");
                assert_eq!(profile.as_deref(), Some("travel_1"));
                assert!(!json);
            }
            other => panic!("expected travel state command, got {other:?}"),
        }
        // clientId is required by the API, so --client is required here too.
        assert!(Cli::try_parse_from(["coven", "travel", "state"]).is_err());
    }

    #[test]
    fn cli_rejects_unknown_hub_job_state() {
        assert!(Cli::try_parse_from(["coven", "hub", "jobs", "--state", "bogus"]).is_err());
    }

    #[test]
    fn cli_rejects_hub_job_detail_combined_with_state_filter() {
        assert!(
            Cli::try_parse_from(["coven", "hub", "jobs", "job-1", "--state", "queued"]).is_err()
        );
    }

    #[test]
    fn cli_parses_sessions_inspection_subcommands() {
        match Cli::parse_from(["coven", "sessions", "show", "sess-1", "--json"]).command {
            Some(Command::Sessions {
                command: Some(SessionsCommand::Show { session_id, json }),
                ..
            }) => {
                assert_eq!(session_id, "sess-1");
                assert!(json);
            }
            other => panic!("expected sessions show, got {other:?}"),
        }
        match Cli::parse_from([
            "coven",
            "sessions",
            "events",
            "sess-1",
            "--after-seq",
            "7",
            "--limit",
            "50",
        ])
        .command
        {
            Some(Command::Sessions {
                command:
                    Some(SessionsCommand::Events {
                        session_id,
                        after_seq,
                        limit,
                        json,
                    }),
                ..
            }) => {
                assert_eq!(session_id, "sess-1");
                assert_eq!(after_seq, Some(7));
                assert_eq!(limit, Some(50));
                assert!(!json);
            }
            other => panic!("expected sessions events, got {other:?}"),
        }
        match Cli::parse_from(["coven", "sessions", "log", "sess-1"]).command {
            Some(Command::Sessions {
                command: Some(SessionsCommand::Log { session_id, json }),
                ..
            }) => {
                assert_eq!(session_id, "sess-1");
                assert!(!json);
            }
            other => panic!("expected sessions log, got {other:?}"),
        }
    }

    #[test]
    fn near_miss_subcommand_ignores_ordinary_prompts() {
        assert_eq!(near_miss_subcommand("refactor"), None);
        assert_eq!(near_miss_subcommand("hello"), None);
        assert_eq!(near_miss_subcommand("explain"), None);
    }

    #[test]
    fn edit_distance_matches_expected_values() {
        assert_eq!(edit_distance("sessions", "sessions"), 0);
        assert_eq!(edit_distance("sesions", "sessions"), 1);
        assert_eq!(edit_distance("", "run"), 3);
        assert_eq!(edit_distance("chat", "wt"), 3);
    }

    #[test]
    fn resolve_session_ref_accepts_unique_prefix_and_rejects_ambiguity() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = store::open_store(&temp_dir.path().join("store.sqlite3"))?;
        let mut record = store::SessionRecord {
            id: "aaaa1111-0000-0000-0000-000000000000".to_string(),
            project_root: "/tmp/project".to_string(),
            harness: "codex".to_string(),
            title: "first".to_string(),
            status: "completed".to_string(),
            exit_code: Some(0),
            archived_at: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            conversation_id: None,
            familiar_id: None,
            execution_binding: None,
            labels: Vec::new(),
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        };
        store::insert_session(&conn, &record)?;
        record.id = "aaab2222-0000-0000-0000-000000000000".to_string();
        record.title = "second".to_string();
        store::insert_session(&conn, &record)?;

        // Unique prefix resolves; exact id resolves; ambiguous and unknown fail.
        assert_eq!(
            resolve_session_ref(&conn, "aaaa")?.id,
            "aaaa1111-0000-0000-0000-000000000000"
        );
        assert_eq!(
            resolve_session_ref(&conn, "aaab2222-0000-0000-0000-000000000000")?.id,
            "aaab2222-0000-0000-0000-000000000000"
        );
        let ambiguous = resolve_session_ref(&conn, "aaa").unwrap_err();
        assert!(ambiguous.to_string().contains("ambiguous"));
        let missing = resolve_session_ref(&conn, "zzzz").unwrap_err();
        assert!(missing.to_string().contains("coven sessions --all"));
        Ok(())
    }

    #[test]
    fn continuation_sibling_preserves_terminal_source_rows() {
        for status in ["completed", "failed", "killed", "orphaned"] {
            let old = store::SessionRecord {
                id: format!("{status}-old"),
                project_root: "/repo".to_string(),
                harness: "claude".to_string(),
                title: "Original title".to_string(),
                status: status.to_string(),
                exit_code: Some(17),
                archived_at: Some("2026-08-01T00:00:00Z".to_string()),
                created_at: "2026-07-31T00:00:00Z".to_string(),
                updated_at: "2026-08-01T00:00:00Z".to_string(),
                conversation_id: None,
                familiar_id: Some("sage".to_string()),
                execution_binding: None,
                labels: vec!["kept".to_string()],
                visibility: "workspace".to_string(),
                external: false,
                transcript_path: Some("/repo/transcript.log".to_string()),
            };
            let snapshot = old.clone();

            let sibling = continuation_sibling_record(
                &old,
                format!("{status}-new"),
                "2026-08-03T00:00:00Z".to_string(),
            );

            assert_eq!(old, snapshot, "{status} source evidence changed");
            assert_eq!(sibling.id, format!("{status}-new"));
            assert_eq!(sibling.status, DEFAULT_SESSION_STATUS);
            assert_eq!(sibling.exit_code, None);
            assert_eq!(sibling.archived_at, None);
            assert_eq!(sibling.conversation_id.as_deref(), Some(old.id.as_str()));
            assert_eq!(sibling.title, old.title);
            assert_eq!(sibling.familiar_id, old.familiar_id);
            assert_eq!(sibling.labels, old.labels);
            assert_eq!(sibling.visibility, old.visibility);
        }
    }

    #[test]
    fn direct_launch_update_session_status_if_current_rejects_deleted_row_without_runner(
    ) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let conn = store::open_store(&temp.path().join("store.sqlite3"))?;
        let session = test_session_record(
            "deleted-before-activation",
            DEFAULT_SESSION_STATUS,
            "codex",
            "Direct launch",
            None,
        );
        store::insert_session(&conn, &session)?;
        store::sacrifice_session(&conn, &session.id)?;
        let runner_invoked = std::cell::Cell::new(false);

        let error = activate_direct_launch_with_runner(&conn, &session.id, || {
            runner_invoked.set(true);
            Ok(())
        })
        .expect_err("a deleted launch row must fail activation");

        assert!(
            error.to_string().contains("harness was not started"),
            "{error:#}"
        );
        assert!(!runner_invoked.get());
        assert!(store::get_session(&conn, &session.id)?.is_none());
        Ok(())
    }

    #[test]
    fn direct_launch_update_session_status_if_current_rejects_terminal_row_without_runner(
    ) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let conn = store::open_store(&temp.path().join("store.sqlite3"))?;
        let session = test_session_record(
            "terminal-before-activation",
            DEFAULT_SESSION_STATUS,
            "codex",
            "Direct launch",
            None,
        );
        store::insert_session(&conn, &session)?;
        store::update_session_status(
            &conn,
            &session.id,
            FAILED_SESSION_STATUS,
            Some(17),
            "2026-08-16T08:00:00Z",
        )?;
        let runner_invoked = std::cell::Cell::new(false);

        let error = activate_direct_launch_with_runner(&conn, &session.id, || {
            runner_invoked.set(true);
            Ok(())
        })
        .expect_err("a terminal launch row must fail activation");

        assert!(
            error.to_string().contains("harness was not started"),
            "{error:#}"
        );
        assert!(!runner_invoked.get());
        let retained = store::get_session(&conn, &session.id)?.expect("terminal row retained");
        assert_eq!(retained.status, FAILED_SESSION_STATUS);
        assert_eq!(retained.exit_code, Some(17));
        Ok(())
    }

    /// `launch_patch_session` now activates through the exact same
    /// `activate_direct_launch_with_runner(&conn, &record.id, || ...)` call
    /// shape as direct launches, instead of a zero-row-blind
    /// `store::update_session_status(...running...)`. These two tests pin
    /// that shape for a patch-launch-style row (harness `codex`, title
    /// `Patch <repo>`, freshly inserted at `DEFAULT_SESSION_STATUS`) so a
    /// future regression back to the blind update is caught even without
    /// spawning a real harness.
    #[test]
    fn launch_patch_session_activation_rejects_sacrificed_row_without_runner() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let conn = store::open_store(&temp.path().join("store.sqlite3"))?;
        let session = test_session_record(
            "patch-sacrificed-before-activation",
            DEFAULT_SESSION_STATUS,
            "codex",
            "Patch openclaw",
            None,
        );
        store::insert_session(&conn, &session)?;
        // Simulate sacrifice racing the patch launch after the row is
        // created but before the harness would have been spawned.
        store::sacrifice_session(&conn, &session.id)?;
        let runner_invoked = std::cell::Cell::new(false);

        let error = activate_direct_launch_with_runner(&conn, &session.id, || {
            runner_invoked.set(true);
            Ok(())
        })
        .expect_err("a sacrificed patch launch row must fail activation");

        assert!(
            error.to_string().contains("harness was not started"),
            "{error:#}"
        );
        assert!(
            !runner_invoked.get(),
            "run_harness_attached must not run for an untracked patch session"
        );
        assert!(store::get_session(&conn, &session.id)?.is_none());
        Ok(())
    }

    #[test]
    fn launch_patch_session_activation_flips_status_before_invoking_runner() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let conn = store::open_store(&temp.path().join("store.sqlite3"))?;
        let session = test_session_record(
            "patch-created-then-activated",
            DEFAULT_SESSION_STATUS,
            "codex",
            "Patch openclaw",
            None,
        );
        store::insert_session(&conn, &session)?;

        let observed_status_when_runner_ran = activate_direct_launch_with_runner(
            &conn,
            &session.id,
            || -> Result<Option<String>> {
                // The CAS flip to `running` must be durable before the
                // harness runner is ever invoked.
                Ok(store::get_session(&conn, &session.id)?.map(|s| s.status))
            },
        )?;

        assert_eq!(
            observed_status_when_runner_ran.as_deref(),
            Some(RUNNING_SESSION_STATUS),
            "runner observed status before activation committed"
        );
        let after = store::get_session(&conn, &session.id)?.expect("row retained");
        assert_eq!(after.status, RUNNING_SESSION_STATUS);
        Ok(())
    }

    #[test]
    fn joined_prompt_rejects_empty_prompt() {
        let error = joined_prompt(&[" ".to_string(), "\t".to_string()]).unwrap_err();

        assert!(
            error.to_string().contains("prompt must not be empty"),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn joined_prompt_joins_prompt_args_with_spaces() -> Result<()> {
        assert_eq!(
            joined_prompt(&["hello".to_string(), "from".to_string(), "coven".to_string()])?,
            "hello from coven"
        );
        Ok(())
    }

    #[test]
    fn stream_json_user_event_synthesis_skips_live_stream_passthrough() {
        assert!(should_synthesize_stream_user_event(
            true, "hello", true, false
        ));
        assert!(should_synthesize_stream_user_event(
            true, "hello", false, false
        ));
        assert!(!should_synthesize_stream_user_event(
            true, "hello", false, true
        ));
        assert!(!should_synthesize_stream_user_event(
            false, "hello", false, false
        ));
        assert!(!should_synthesize_stream_user_event(true, "", true, false));
    }

    #[test]
    fn session_title_uses_provided_title_when_present() {
        assert_eq!(
            session_title(Some(" Custom title "), "prompt text"),
            "Custom title"
        );
    }

    #[test]
    fn session_title_uses_first_48_prompt_chars_by_default() {
        let prompt = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

        assert_eq!(
            session_title(None, prompt),
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUV"
        );
    }

    #[test]
    fn install_sha256_prefers_the_built_in_pin() {
        let pin = "a".repeat(64);
        // Pin only.
        assert_eq!(
            resolve_install_sha256(Some(&pin), None, "0.6.1", "x.tar.gz").unwrap(),
            pin
        );
        // Matching flag is redundant but allowed (case-insensitive).
        assert_eq!(
            resolve_install_sha256(Some(&pin), Some(&pin.to_uppercase()), "0.6.1", "x.tar.gz")
                .unwrap(),
            pin
        );
        // Flag fills in only when no pin exists.
        let flag = "b".repeat(64);
        assert_eq!(
            resolve_install_sha256(None, Some(&flag), "0.9.9", "x.tar.gz").unwrap(),
            flag
        );
    }

    #[test]
    fn install_sha256_rejects_contradiction_and_missing_pin() {
        let pin = "a".repeat(64);
        let flag = "b".repeat(64);
        let err = resolve_install_sha256(Some(&pin), Some(&flag), "0.6.1", "x.tar.gz")
            .expect_err("contradicting flag must not override the pin");
        assert!(err.to_string().contains("contradicts the built-in pin"));

        let err = resolve_install_sha256(None, None, "0.9.9", "x.tar.gz")
            .expect_err("no pin and no flag must fail closed");
        assert!(err.to_string().contains("pass --sha256"));
    }

    #[test]
    fn cli_defaults_to_magical_tui_when_no_subcommand_is_provided() {
        let cli = Cli::parse_from(["coven"]);

        assert!(cli.command.is_none());
    }

    #[test]
    fn cli_accepts_bare_prompt_as_cast_spell() {
        let parsed = Cli::try_parse_from(["coven", "fix tests"])
            .expect("bare prompt should be accepted for script-friendly Cast input");

        assert!(parsed.command.is_none());
        assert_eq!(parsed.prompt, vec!["fix tests"]);
    }

    #[test]
    fn cli_accepts_explicit_tui_command() {
        let cli = Cli::parse_from(["coven", "tui"]);

        match cli.command {
            Some(Command::Tui {
                native: false,
                browser: None,
            }) => {}
            other => panic!("expected tui command, got {other:?}"),
        }
    }

    #[test]
    fn cli_accepts_native_tui_opt_in() {
        let cli = Cli::parse_from(["coven", "tui", "--native"]);

        assert!(matches!(
            cli.command,
            Some(Command::Tui {
                native: true,
                browser: None
            })
        ));
    }

    #[test]
    fn cli_accepts_terminal_browser_without_engine() {
        let cli = Cli::parse_from(["coven", "tui", "--browser"]);
        assert!(matches!(
            cli.command,
            Some(Command::Tui {
                browser: Some(None),
                native: false
            })
        ));
    }

    #[test]
    fn cli_accepts_github_project_only_as_browser_argument() {
        let cli = Cli::parse_from(["coven", "tui", "--browser", "OpenCoven/coven"]);
        assert!(matches!(
            cli.command,
            Some(Command::Tui {
                browser: Some(Some(_)),
                ..
            })
        ));
        assert!(Cli::try_parse_from(["coven", "tui", "--browser", "https://example.org"]).is_err());
    }

    #[test]
    fn cli_accepts_chat_command() {
        let cli = Cli::parse_from(["coven", "chat"]);

        match cli.command {
            Some(Command::Chat) => {}
            other => panic!("expected chat command, got {other:?}"),
        }
    }

    #[test]
    fn legacy_tui_uses_chat_shell_for_interactive_terminals() {
        assert_eq!(
            interactive_shell_route(true, true),
            InteractiveShellRoute::Chat
        );
    }

    #[test]
    fn legacy_tui_keeps_plain_cast_output_for_pipes() {
        assert_eq!(
            interactive_shell_route(true, false),
            InteractiveShellRoute::PlainCast
        );
        assert_eq!(
            interactive_shell_route(false, true),
            InteractiveShellRoute::PlainCast
        );
        assert_eq!(
            interactive_shell_route(false, false),
            InteractiveShellRoute::PlainCast
        );
    }

    #[test]
    fn windows_codex_prompt_uses_completing_noninteractive_mode() {
        assert_eq!(
            harness_launch_mode("codex", true, true, true),
            harness::HarnessLaunchMode::NonInteractive
        );
    }

    #[test]
    fn launch_mode_preserves_interactive_claude_and_non_windows_codex() {
        assert_eq!(
            harness_launch_mode("claude", true, true, true),
            harness::HarnessLaunchMode::Interactive
        );
        assert_eq!(
            harness_launch_mode("codex", true, true, false),
            harness::HarnessLaunchMode::Interactive
        );
        assert_eq!(
            harness_launch_mode("codex", false, true, false),
            harness::HarnessLaunchMode::NonInteractive
        );
    }

    #[test]
    fn magical_tui_frame_opens_with_cast_identity_and_lists_core_commands() {
        let frame = render_magical_tui_frame_plain(1);

        // Identity line replaces the old "CovenCLI" header + "Welcome back" salute.
        assert!(frame.contains("Cast"));
        assert!(!frame.contains("CovenCLI"));
        assert!(!frame.contains("Welcome back"));
        // Core commands still render in the visible window (selection 1).
        assert!(frame.contains("/start"));
        assert!(frame.contains("/help"));
        assert!(frame.contains("/run"));
        // Selection arrow uses the thin guillemet (Unicode 203A), not ASCII `>`.
        assert!(
            frame.contains('›'),
            "selected row should render with Unicode 203A"
        );
    }

    #[test]
    fn magical_tui_lists_full_slash_command_suite() {
        let slashes = magical_tui_items()
            .iter()
            .map(|item| item.slash)
            .collect::<Vec<_>>();

        assert_eq!(
            slashes,
            vec![
                "/start",
                "/help",
                "/tui",
                "/doctor",
                "/daemon",
                "/status",
                "/run",
                "/patch",
                "/sessions",
                "/all",
                "/attach",
                "/summon",
                "/archive",
                "/sacrifice",
                "/quit",
            ]
        );
    }

    #[test]
    fn magical_tui_selection_wraps_around() {
        assert_eq!(
            move_magical_tui_selection(0, MagicalTuiMove::Up),
            magical_tui_items().len() - 1
        );
        assert_eq!(
            move_magical_tui_selection(magical_tui_items().len() - 1, MagicalTuiMove::Down),
            0
        );
    }

    #[test]
    fn magical_tui_frame_previews_selected_action() {
        let frame = render_magical_tui_frame_plain(0);

        // The "Selected command" panel collapses to compact spell/detail rows.
        assert!(frame.contains("spell"));
        assert!(frame.contains("detail"));
        assert!(frame.contains("/start"));
        assert!(frame.contains("Setup check"));
        // The decorative "Store: ~/.coven" footer is gone per design contract.
        assert!(!frame.contains("Store:"));
    }

    #[test]
    fn magical_tui_frame_surfaces_command_rail_and_snapshot_for_newcomers() {
        let frame = render_magical_tui_frame_plain(6);

        // Two-lane body: left command rail + right snapshot lane.
        assert!(frame.contains("Commands"));
        assert!(frame.contains("Snapshot"));
        // Snapshot label column is rendered in lowercase per the contract.
        assert!(frame.contains("project"));
        assert!(frame.contains("harness"));
        assert!(frame.contains("daemon"));
        // /run is in the visible window when selection sits on it.
        assert!(frame.contains("/run"));
        assert!(frame.contains("Run an agent"));
        // Single-line footer hint, dot-separated.
        assert!(frame.contains("enter run"));
        assert!(frame.contains("esc quit"));
    }

    #[test]
    fn magical_tui_frame_renders_prompt_input() {
        let frame = render_magical_tui_frame_plain_with_input(0, "summarize the repo", 76);

        assert!(frame.contains("> summarize the repo"));
    }

    #[test]
    fn magical_tui_frame_wraps_prompt_in_thin_horizontal_rules() {
        let frame = render_magical_tui_frame_plain_with_input(0, "summarize the repo", 76);

        // No `+--+` corner art; single horizontal rule above and below the prompt.
        assert!(!frame.contains("+--"));
        assert!(!frame.contains("Ask anything"));
        assert!(
            frame.contains("─"),
            "prompt should be flanked by thin rules"
        );
        // The prompt itself is the bare `> input` line, no inner `|` bezels.
        assert!(frame.contains("> summarize the repo"));
        assert!(!frame.contains("| > summarize the repo"));
    }

    #[test]
    fn magical_tui_frame_drops_decorative_graph_and_task_inbox() {
        let frame = render_magical_tui_frame_plain(0);

        // Workspace map graph art, task inbox, and "Selected command" panel
        // are all removed per the Phase 1 design contract.
        assert!(!frame.contains("[memory]"));
        assert!(!frame.contains("[gateway]"));
        assert!(!frame.contains("[ ] inspect repo"));
        assert!(!frame.contains("Workspace map"));
        assert!(!frame.contains("Task inbox"));
        assert!(!frame.contains("Selected command"));
    }

    #[test]
    fn magical_tui_frame_avoids_emoji_and_decorative_ascii_chrome() {
        let frame = render_magical_tui_frame_plain(0);

        // No emoji or pictographs sneak in (BMP-only, no codepoints past U+2FFF
        // except whitelisted typography we use in the frame).
        for ch in frame.chars() {
            let code = ch as u32;
            let allowed = ch == '\n'
                || ch == '\r'
                || ch.is_ascii()
                || ch == '─'   // Unicode 2500 thin horizontal rule
                || ch == '›'   // Unicode 203A selected-row marker
                || ch == '·'   // Unicode 00B7 separator
                || ch == '↑'
                || ch == '↓'
                || ch == '…'; // Unicode 2026 truncation marker from fit_chars
            assert!(
                allowed,
                "unexpected glyph in launcher frame: {ch:?} (U+{code:04X})"
            );
        }
        // No ASCII corner-box chrome remains.
        assert!(!frame.contains("+--"));
        assert!(!frame.contains("--+"));
    }

    #[test]
    fn magical_tui_frame_follows_phase1_hierarchy() {
        let frame = render_magical_tui_frame_plain(0);

        // identity → prompt → commands + snapshot → action preview → footer
        assert!(frame.contains("Cast"));
        assert!(frame.contains("Commands"));
        assert!(frame.contains("Snapshot"));
        assert!(frame.contains("spell"));
        assert!(frame.contains("detail"));
        // Single-line dim footer, no `|` separators.
        assert!(frame.contains("enter run"));
        assert!(frame.contains("↑↓ select"));
        assert!(frame.contains("esc quit"));
        assert!(frame.contains("ctrl+u clear"));
        assert!(!frame.contains("Empty Enter"));
    }

    #[test]
    fn magical_tui_frame_keeps_blank_input_placeholder_dim() {
        let frame = render_magical_tui_frame_plain(0);
        // Empty prompt shows the placeholder copy; no `Ask anything` label.
        assert!(frame.contains("> type a task or /run codex"));
    }

    #[test]
    fn magical_tui_frame_windows_long_command_list_with_scroll_hint() {
        // Selection sits well past the visible window — scroll hint must
        // appear and the selected slash must still be in the rendered rail.
        let frame = render_magical_tui_frame_plain(13); // /sacrifice
        assert!(frame.contains("/sacrifice"));
        assert!(frame.contains("of 15"));
    }

    #[test]
    fn magical_tui_frame_stays_within_supported_screen_widths() {
        for inner_width in [18, 24, 34, 76, 96] {
            let frame = render_magical_tui_frame_plain_with_width(3, inner_width);

            for line in frame.lines() {
                assert!(
                    line.chars().count() <= inner_width,
                    "line exceeded width {inner_width}: {line}"
                );
            }
        }
    }

    #[test]
    fn magical_tui_width_tracks_terminal_columns_without_overflowing() {
        assert_eq!(
            magical_tui_inner_width_for_columns(120),
            MAGICAL_TUI_MAX_INNER_WIDTH
        );
        assert_eq!(magical_tui_inner_width_for_columns(80), 78);
        assert_eq!(magical_tui_inner_width_for_columns(36), 34);
    }

    #[test]
    fn magical_tui_frame_truncates_narrow_rows_with_ellipsis() {
        let frame = render_magical_tui_frame_plain_with_width(1, 34);

        assert!(frame.contains("/run"));
        assert!(frame.contains('…'));
        for line in frame.lines() {
            assert!(
                line.chars().count() <= 36,
                "line exceeded requested narrow frame: {line}"
            );
        }
    }

    #[test]
    fn magical_tui_raw_terminal_frame_uses_crlf_to_avoid_stair_step_rendering() {
        let frame = render_magical_tui_frame_for_raw_terminal(0, "");

        assert!(frame.contains("\r\n"));
        assert!(!frame.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn magical_tui_input_routes_plain_language_to_default_prompt() -> Result<()> {
        assert_eq!(
            parse_magical_tui_input("fix the failing tests")?,
            MagicalTuiRequest::NaturalPrompt("fix the failing tests".to_string())
        );
        Ok(())
    }

    #[test]
    fn magical_tui_input_routes_harness_slash_commands() -> Result<()> {
        assert_eq!(
            parse_magical_tui_input("/run codex explain this repo")?,
            MagicalTuiRequest::HarnessPrompt {
                harness: "codex".to_string(),
                prompt: "explain this repo".to_string(),
            }
        );
        assert_eq!(
            parse_magical_tui_input("/claude review the diff")?,
            MagicalTuiRequest::HarnessPrompt {
                harness: "claude".to_string(),
                prompt: "review the diff".to_string(),
            }
        );
        Ok(())
    }

    #[test]
    fn magical_tui_input_routes_session_slash_commands() -> Result<()> {
        assert_eq!(
            parse_magical_tui_input("/attach abc123")?,
            MagicalTuiRequest::AttachSession("abc123".to_string())
        );
        Ok(())
    }

    #[test]
    fn cast_non_interactive_frame_introduces_cast_and_shows_examples() {
        let project = PathBuf::from("/tmp/some-repo");
        let frame = cast_non_interactive_frame_for_test(Some(&project), Some("codex"));

        assert!(frame.contains("Cast"), "frame is missing the Cast salute");
        assert!(frame.contains("Coven familiar"));
        assert!(frame.contains("/tmp/some-repo"));
        assert!(frame.contains("codex"));
        assert!(frame.contains("fix the failing tests"));
        assert!(frame.contains("run claude polish the README"));
        assert!(frame.contains("/sessions"));
    }

    #[test]
    fn cast_parses_natural_text_as_default_harness_spell() {
        let intent = parse_spell("fix the failing tests").expect("parse");
        match intent {
            CastIntent::NaturalSpell { prompt } => assert_eq!(prompt, "fix the failing tests"),
            _ => panic!("expected natural spell"),
        }
    }

    #[test]
    fn cast_routes_run_claude_plain_language_to_claude() {
        let intent = parse_spell("run claude polish the README").expect("parse");
        match intent {
            CastIntent::HarnessSpell { harness, prompt } => {
                assert_eq!(harness, CastHarness::Claude);
                assert_eq!(prompt, "polish the README");
            }
            _ => panic!("expected harness spell"),
        }
    }

    #[test]
    fn cast_routes_sessions_keyword_to_session_browser() {
        let intent = parse_spell("sessions").expect("parse");
        assert!(matches!(intent, CastIntent::OpenSessions));
    }

    #[test]
    fn cast_plan_picks_safe_default_harness_for_natural_spell() {
        let plan = build_plan(parse_spell("fix the failing tests").unwrap(), || {
            Some(CastHarness::Codex)
        })
        .unwrap();

        assert_eq!(plan.risk(), CastRisk::Safe);
        let harness = plan.harness.expect("default harness should be resolved");
        assert_eq!(harness.harness, CastHarness::Codex);
        assert!(plan
            .steps
            .iter()
            .any(|step| step.kind == CastStepKind::LaunchSession));
    }

    #[test]
    fn cast_plan_marks_publish_spells_as_confirmation_required() {
        let plan = build_plan(
            parse_spell("publish the new crate to crates.io").unwrap(),
            || Some(CastHarness::Codex),
        )
        .unwrap();

        assert_eq!(plan.risk(), CastRisk::Confirm);
    }

    #[test]
    fn cast_plan_for_sacrifice_describes_typed_confirm_in_copy() {
        let plan = build_plan(parse_spell("/sacrifice abcdef123456").unwrap(), || {
            Some(CastHarness::Codex)
        })
        .unwrap();

        let inform_note = plan
            .steps
            .iter()
            .find(|step| matches!(step.kind, CastStepKind::Inform))
            .expect("sacrifice plan should include an inform step");
        assert!(
            inform_note.note.to_lowercase().contains("typed"),
            "sacrifice inform should describe typed-word confirm, got {:?}",
            inform_note.note
        );
        match plan.decision {
            SafetyDecision::Confirm { suggestion, .. } => {
                assert!(
                    suggestion.contains("`sacrifice`"),
                    "sacrifice suggestion should name the typed-confirm word, got {suggestion:?}"
                );
            }
            other => panic!("expected confirm, got {other:?}"),
        }
    }

    #[test]
    fn cli_accepts_daemon_start_status_stop_restart_and_hidden_serve_commands() {
        for subcommand in ["start", "status", "stop", "restart", "serve"] {
            let cli = Cli::parse_from(["coven", "daemon", subcommand]);
            match cli.command {
                Some(Command::Daemon { .. }) => {}
                other => panic!("expected daemon command, got {other:?}"),
            }
        }
    }

    #[test]
    fn cli_run_defaults_to_attached_and_accepts_detach() {
        let attached = Cli::parse_from(["coven", "run", "codex", "hello"]);
        let detached = Cli::parse_from(["coven", "run", "codex", "hello", "--detach"]);

        match attached.command {
            Some(Command::Run { detach, .. }) => assert!(!detach),
            other => panic!("expected run command, got {other:?}"),
        }

        match detached.command {
            Some(Command::Run { detach, .. }) => assert!(detach),
            other => panic!("expected run command, got {other:?}"),
        }
    }

    #[test]
    fn cli_run_accepts_repeatable_add_dir() {
        let cli = Cli::parse_from([
            "coven",
            "run",
            "codex",
            "hello",
            "--add-dir",
            "/tmp/roots/a",
            "--add-dir",
            "/tmp/roots/b",
        ]);
        match cli.command {
            Some(Command::Run { add_dir, .. }) => assert_eq!(
                add_dir,
                vec!["/tmp/roots/a".to_string(), "/tmp/roots/b".to_string()]
            ),
            other => panic!("expected run command, got {other:?}"),
        }
    }

    #[test]
    fn run_help_advertises_add_dir_for_capability_probes() {
        use clap::CommandFactory;
        // Cave gates granted-root forwarding on `coven run --help` matching
        // /(^|\s)--add-dir(?![\w-])/m; the flag must render in the help text.
        let mut cmd = Cli::command();
        let run = cmd
            .find_subcommand_mut("run")
            .expect("run subcommand exists");
        let help = run.render_long_help().to_string();
        assert!(
            help.lines().any(|line| line
                .split_whitespace()
                .any(|token| token == "--add-dir" || token.starts_with("--add-dir <"))),
            "run --help must advertise --add-dir for Cave's capability probe:\n{help}"
        );
    }

    #[test]
    fn adapter_install_help_does_not_duplicate_the_recipe_registry() {
        use clap::CommandFactory;

        let mut cmd = Cli::command();
        let adapter = cmd
            .find_subcommand_mut("adapter")
            .expect("adapter subcommand exists");
        let install = adapter
            .find_subcommand_mut("install")
            .expect("adapter install subcommand exists");
        let help = install.render_long_help().to_string();

        assert!(help.contains("Adapter recipe to install"));
        for recipe in harness::known_adapter_recipe_names() {
            assert!(
                !help.contains(recipe),
                "adapter install help must not hardcode recipe `{recipe}`:\n{help}"
            );
        }
    }

    #[test]
    fn cli_accepts_attach_command() {
        let cli = Cli::parse_from(["coven", "attach", "session-1"]);

        match cli.command {
            Some(Command::Attach { session_id }) => assert_eq!(session_id, "session-1"),
            other => panic!("expected attach command, got {other:?}"),
        }
    }

    #[test]
    fn cli_accepts_coven_session_ritual_verbs() {
        let sessions = Cli::parse_from(["coven", "sessions", "--all"]);
        match sessions.command {
            Some(Command::Sessions {
                all,
                manage,
                plain,
                json,
                ..
            }) => {
                assert!(all);
                assert!(!manage);
                assert!(!plain);
                assert!(!json);
            }
            other => panic!("expected sessions command, got {other:?}"),
        }

        let managed = Cli::parse_from(["coven", "sessions", "--manage"]);
        match managed.command {
            Some(Command::Sessions { manage, plain, .. }) => {
                assert!(manage);
                assert!(!plain);
            }
            other => panic!("expected sessions command, got {other:?}"),
        }

        let json = Cli::parse_from(["coven", "sessions", "--json"]);
        match json.command {
            Some(Command::Sessions { json, .. }) => assert!(json),
            other => panic!("expected sessions command, got {other:?}"),
        }

        let summon = Cli::parse_from(["coven", "summon", "session-1"]);
        match summon.command {
            Some(Command::Summon { session_id }) => assert_eq!(session_id, "session-1"),
            other => panic!("expected summon command, got {other:?}"),
        }

        let archive = Cli::parse_from(["coven", "archive", "session-1"]);
        match archive.command {
            Some(Command::Archive { session_id }) => assert_eq!(session_id, "session-1"),
            other => panic!("expected archive command, got {other:?}"),
        }

        let sacrifice = Cli::parse_from(["coven", "sacrifice", "session-1", "--yes"]);
        match sacrifice.command {
            Some(Command::Sacrifice { session_id, yes }) => {
                assert_eq!(session_id, "session-1");
                assert!(yes);
            }
            other => panic!("expected sacrifice command, got {other:?}"),
        }

        let vacuum = Cli::parse_from(["coven", "vacuum"]);
        assert!(matches!(vacuum.command, Some(Command::Vacuum)));
    }

    #[test]
    fn cli_parses_ward_migrate_options() {
        let cli = Cli::parse_from([
            "coven",
            "ward",
            "migrate",
            "--familiar",
            "nova",
            "--fingerprint",
            "SHA256:test-principal",
            "--apply",
        ]);

        match cli.command {
            Some(Command::Ward {
                command:
                    WardCommand::Migrate {
                        familiar,
                        fingerprint,
                        apply,
                    },
            }) => {
                assert_eq!(familiar.as_deref(), Some("nova"));
                assert_eq!(fingerprint, "SHA256:test-principal");
                assert!(apply);
            }
            other => panic!("expected ward migrate command, got {other:?}"),
        }
    }

    #[test]
    fn cli_parses_familiar_ledger_commands() {
        let cli = Cli::parse_from([
            "coven",
            "familiar-ledger",
            "revoke",
            "familiar-revision:abc:2",
            "--reason",
            "compromised",
            "--json",
        ]);
        match cli.command {
            Some(Command::FamiliarLedger {
                command:
                    familiar_cli::FamiliarCommand::Revoke {
                        revision,
                        reason,
                        json,
                    },
            }) => {
                assert_eq!(revision, "familiar-revision:abc:2");
                assert_eq!(reason, "compromised");
                assert!(json);
            }
            other => panic!("expected familiar revoke command, got {other:?}"),
        }
        // `--reason` is required.
        assert!(Cli::try_parse_from([
            "coven",
            "familiar-ledger",
            "revoke",
            "familiar-revision:abc:2"
        ])
        .is_err());
        // `coven familiar <id>` still shows one familiar's Ward surface.
        assert!(matches!(
            Cli::parse_from(["coven", "familiar", "sage"]).command,
            Some(Command::Familiars { id: Some(_), .. })
        ));
    }

    #[test]
    fn cli_parses_familiar_create() {
        for parent in ["familiar", "familiars"] {
            let Some(Command::Familiars {
                command: Some(create),
                id: None,
                json: false,
            }) = Cli::parse_from([
                "coven",
                parent,
                "create",
                "Night Owl",
                "--id",
                "owl",
                "--emoji",
                "🦉",
                "--role",
                "Research",
                "--description",
                "Reads late.",
                "--json",
            ])
            .command
            else {
                panic!("expected `coven {parent} create` to parse as the create subcommand");
            };
            assert_eq!(
                create,
                familiar_create::FamiliarsCommand::Create {
                    display_name: "Night Owl".into(),
                    id: Some("owl".into()),
                    emoji: Some("🦉".into()),
                    role: Some("Research".into()),
                    description: Some("Reads late.".into()),
                    json: true,
                }
            );
        }
        assert!(matches!(
            Cli::parse_from(["coven", "familiar", "create", "Astra"]).command,
            Some(Command::Familiars {
                command: Some(familiar_create::FamiliarsCommand::Create {
                    id: None,
                    emoji: None,
                    role: None,
                    description: None,
                    json: false,
                    ..
                }),
                ..
            })
        ));
        // The display name is required, and the roster's own arguments do
        // not combine with the subcommand.
        assert!(Cli::try_parse_from(["coven", "familiar", "create"]).is_err());
        assert!(Cli::try_parse_from(["coven", "familiars", "--json", "create", "Astra"]).is_err());
    }

    #[test]
    fn cli_parses_ward_approve_options() {
        let cli = Cli::parse_from([
            "coven",
            "ward",
            "approve",
            "018f6e9d-4d20-7e42-b9f1-6bdb1bb35165",
            "--note",
            "reviewed identity change",
            "--json",
        ]);

        match cli.command {
            Some(Command::Ward {
                command: WardCommand::Approve { id, note, json },
            }) => {
                assert_eq!(id, "018f6e9d-4d20-7e42-b9f1-6bdb1bb35165");
                assert_eq!(note.as_deref(), Some("reviewed identity change"));
                assert!(json);
            }
            other => panic!("expected ward approve command, got {other:?}"),
        }
    }

    #[test]
    fn cli_parses_bare_ward_approve() {
        let cli = Cli::parse_from([
            "coven",
            "ward",
            "approve",
            "018f6e9d-4d20-7e42-b9f1-6bdb1bb35165",
        ]);

        match cli.command {
            Some(Command::Ward {
                command: WardCommand::Approve { id, note, json },
            }) => {
                assert_eq!(id, "018f6e9d-4d20-7e42-b9f1-6bdb1bb35165");
                assert!(note.is_none());
                assert!(!json);
            }
            other => panic!("expected bare ward approve command, got {other:?}"),
        }
    }

    #[test]
    fn cli_parses_ward_reject_options() {
        let cli = Cli::parse_from([
            "coven",
            "ward",
            "reject",
            "018f6e9d-4d20-7e42-b9f1-6bdb1bb35165",
            "--note",
            "needs revision",
            "--json",
        ]);

        match cli.command {
            Some(Command::Ward {
                command: WardCommand::Reject { id, note, json },
            }) => {
                assert_eq!(id, "018f6e9d-4d20-7e42-b9f1-6bdb1bb35165");
                assert_eq!(note.as_deref(), Some("needs revision"));
                assert!(json);
            }
            other => panic!("expected ward reject command, got {other:?}"),
        }
    }

    #[test]
    fn cli_accepts_logs_prune_options() {
        let cli = Cli::parse_from([
            "coven",
            "logs",
            "prune",
            "--dry-run",
            "--raw-days",
            "3",
            "--event-days",
            "14",
        ]);

        match cli.command {
            Some(Command::Logs {
                command:
                    LogsCommand::Prune {
                        dry_run,
                        raw_days,
                        event_days,
                    },
            }) => {
                assert!(dry_run);
                assert_eq!(raw_days, Some(3));
                assert_eq!(event_days, Some(14));
            }
            other => panic!("expected logs prune command, got {other:?}"),
        }
    }

    #[test]
    fn logs_prune_rejects_malformed_privacy_config_without_deleting_events() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let store_path = home.join(STORE_FILE_NAME);
        let conn = store::open_store(&store_path)?;
        store::insert_session(
            &conn,
            &test_session_record("prune-session", "completed", "codex", "Prune test", None),
        )?;
        store::insert_event(
            &conn,
            &store::EventRecord {
                seq: 0,
                id: "old-event".to_string(),
                session_id: "prune-session".to_string(),
                kind: "output".to_string(),
                payload_json: r#"{"message":"old"}"#.to_string(),
                created_at: "2000-01-01T00:00:00Z".to_string(),
            },
        )?;
        drop(conn);
        std::fs::write(home.join("privacy.toml"), "log_retention_days = [")?;

        let result = prune_logs_at_home(home, false, None, None);
        let conn = store::open_store(&store_path)?;
        let remaining = store::list_events(&conn, "prune-session")?;

        assert!(
            result.is_err() && remaining.len() == 1,
            "malformed privacy config must fail closed; result={result:?}, remaining_events={}",
            remaining.len()
        );
        Ok(())
    }

    #[test]
    fn logs_prune_rejects_malformed_privacy_config_without_creating_store() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let store_path = home.join(STORE_FILE_NAME);
        std::fs::write(home.join("privacy.toml"), "log_retention_days = [")?;

        let result = prune_logs_at_home(home, false, None, None);

        assert!(
            result.is_err() && !store_path.exists(),
            "malformed privacy config must fail before store access; result={result:?}, store_exists={}",
            store_path.exists()
        );
        Ok(())
    }

    #[test]
    fn cli_accepts_adapter_list_and_doctor_commands() {
        let list = Cli::parse_from(["coven", "adapter", "list", "--json"]);
        match list.command {
            Some(Command::Adapter {
                command: AdapterCommand::List { json },
            }) => assert!(json),
            other => panic!("expected adapter list command, got {other:?}"),
        }

        let doctor_one = Cli::parse_from(["coven", "adapter", "doctor", "claude"]);
        match doctor_one.command {
            Some(Command::Adapter {
                command: AdapterCommand::Doctor { adapter, json },
            }) => {
                assert_eq!(adapter.as_deref(), Some("claude"));
                assert!(!json);
            }
            other => panic!("expected adapter doctor command, got {other:?}"),
        }

        let doctor_json = Cli::parse_from(["coven", "adapter", "doctor", "--json"]);
        match doctor_json.command {
            Some(Command::Adapter {
                command: AdapterCommand::Doctor { adapter, json },
            }) => {
                assert_eq!(adapter, None);
                assert!(json);
            }
            other => panic!("expected adapter doctor command, got {other:?}"),
        }

        let install = Cli::parse_from(["coven", "adapter", "install", "hermes"]);
        match install.command {
            Some(Command::Adapter {
                command: AdapterCommand::Install { adapter },
            }) => assert_eq!(adapter, "hermes"),
            other => panic!("expected adapter install command, got {other:?}"),
        }
    }

    #[test]
    fn sessions_command_opens_browser_for_humans_and_plain_tables_for_scripts() {
        assert_eq!(
            sessions_command_mode(true, true, false, false, false),
            SessionsCommandMode::Browser
        );
        assert_eq!(
            sessions_command_mode(false, true, false, false, false),
            SessionsCommandMode::List
        );
        assert_eq!(
            sessions_command_mode(false, false, true, false, false),
            SessionsCommandMode::Browser
        );
        assert_eq!(
            sessions_command_mode(true, true, true, true, false),
            SessionsCommandMode::List
        );
        assert_eq!(
            sessions_command_mode(true, true, true, true, true),
            SessionsCommandMode::Json
        );
    }

    #[test]
    fn sacrifice_requires_explicit_yes() {
        let err = confirm_sacrifice("session-1", false).unwrap_err();
        assert_eq!(
            err.to_string(),
            "sacrifice permanently deletes eligible non-running session `session-1` and its events; adopted or reserved sessions are retained; rerun with --yes to confirm"
        );
        assert!(confirm_sacrifice("session-1", true).is_ok());
    }

    #[test]
    fn sacrifice_help_qualifies_adoption_retention() {
        use clap::CommandFactory;

        let mut command = Cli::command();
        let sacrifice = command
            .find_subcommand_mut("sacrifice")
            .expect("sacrifice subcommand exists");
        let about = sacrifice
            .get_about()
            .expect("sacrifice subcommand has about text")
            .to_string();

        assert_eq!(
            about,
            "Permanently delete an eligible non-running session and its events; adopted or reserved sessions are retained"
        );
    }

    #[test]
    fn printable_event_text_extracts_output_payload() {
        let event = store::EventRecord {
            seq: 0,
            id: "event-1".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: r#"{"data":"hello\n"}"#.to_string(),
            created_at: "2026-04-27T10:00:00Z".to_string(),
        };

        assert_eq!(printable_event_text(&event).as_deref(), Some("hello\n"));
    }

    #[test]
    fn cancelled_error_downcasts_and_keeps_its_message() {
        // `main` relies on downcasting through anyhow to pick the neutral
        // voice for a user cancel; guard that path and the message.
        let err: anyhow::Error =
            Cancelled("Cancelled. The harness was not launched.".to_string()).into();
        let cancelled = err
            .downcast_ref::<Cancelled>()
            .expect("Cancelled must survive the anyhow round-trip");
        assert_eq!(cancelled.0, "Cancelled. The harness was not launched.");
        assert_eq!(
            cancelled.to_string(),
            "Cancelled. The harness was not launched."
        );
    }

    #[test]
    fn printable_event_text_formats_exit_payload() {
        let event = store::EventRecord {
            seq: 0,
            id: "event-1".to_string(),
            session_id: "session-1".to_string(),
            kind: "exit".to_string(),
            payload_json: r#"{"status":"completed","exitCode":0}"#.to_string(),
            created_at: "2026-04-27T10:00:00Z".to_string(),
        };

        assert_eq!(
            printable_event_text(&event).as_deref(),
            Some("\n[coven session completed (exit code 0)]\n")
        );
    }

    #[cfg(unix)]
    #[test]
    fn daemon_response_status_line_parses_to_code() {
        assert_eq!(
            parse_http_status("HTTP/1.1 202 Accepted\r\n\r\n{}").ok(),
            Some(202)
        );
        assert_eq!(
            parse_http_status("HTTP/1.1 409 Conflict\r\n\r\n{}").ok(),
            Some(409)
        );
        assert!(parse_http_status("garbage").is_err());
    }

    #[test]
    fn tui_key_handling_accepts_press_events_only() {
        assert!(is_key_press(KeyEventKind::Press));
        assert!(!is_key_press(KeyEventKind::Repeat));
        assert!(!is_key_press(KeyEventKind::Release));
    }

    #[test]
    fn cli_accepts_patch_with_only_name() {
        let cli = Cli::parse_from(["coven", "patch", "openclaw"]);

        match cli.command {
            Some(Command::Patch {
                name,
                issue,
                repo,
                harness,
                verify,
                non_interactive,
                dry_run,
                keep_session,
            }) => {
                assert_eq!(name.as_deref(), Some("openclaw"));
                assert!(issue.is_empty());
                assert!(repo.is_none());
                assert!(harness.is_none());
                assert!(verify.is_none());
                assert!(!non_interactive);
                assert!(!dry_run);
                assert!(!keep_session);
            }
            other => panic!("expected patch command, got {other:?}"),
        }
    }

    #[test]
    fn cli_accepts_patch_with_name_and_full_flag_set() {
        let cli = Cli::parse_from([
            "coven",
            "patch",
            "openclaw",
            "fix auth order",
            "--repo",
            "/repo/openclaw",
            "--harness",
            "codex",
            "--verify",
            "pnpm-check",
            "--non-interactive",
            "--dry-run",
            "--keep-session",
        ]);

        match cli.command {
            Some(Command::Patch {
                name,
                issue,
                repo,
                harness,
                verify,
                non_interactive,
                dry_run,
                keep_session,
            }) => {
                assert_eq!(name.as_deref(), Some("openclaw"));
                assert_eq!(issue, vec!["fix auth order".to_string()]);
                assert_eq!(repo.as_deref(), Some(Path::new("/repo/openclaw")));
                assert_eq!(harness.as_deref(), Some("codex"));
                assert_eq!(verify.as_deref(), Some("pnpm-check"));
                assert!(non_interactive);
                assert!(dry_run);
                assert!(keep_session);
            }
            other => panic!("expected patch command, got {other:?}"),
        }
    }

    #[test]
    fn cli_accepts_patch_with_no_name() {
        let cli = Cli::parse_from(["coven", "patch"]);

        match cli.command {
            Some(Command::Patch { name, issue, .. }) => {
                assert!(name.is_none());
                assert!(issue.is_empty());
            }
            other => panic!("expected patch command, got {other:?}"),
        }
    }

    #[test]
    fn cli_rejects_conflicting_sessions_output_modes() {
        for args in [
            ["coven", "sessions", "--json", "--plain"],
            ["coven", "sessions", "--json", "--manage"],
            ["coven", "sessions", "--plain", "--manage"],
        ] {
            assert!(
                Cli::try_parse_from(args).is_err(),
                "sessions output modes should be mutually exclusive: {args:?}"
            );
        }
    }

    #[test]
    fn joined_optional_issue_returns_none_for_guided_mode() -> Result<()> {
        assert_eq!(joined_optional_issue(vec![])?, None);
        Ok(())
    }

    #[test]
    fn joined_optional_issue_joins_fast_issue_text() -> Result<()> {
        assert_eq!(
            joined_optional_issue(vec!["fix".to_string(), "auth".to_string()])?,
            Some("fix auth".to_string())
        );
        Ok(())
    }

    #[test]
    fn format_session_line_prints_id_status_harness_and_title() {
        let session = store::SessionRecord {
            id: "550e8400-e29b-41d4-a716-446655440000".to_string(),
            project_root: "/tmp/project".to_string(),
            harness: "codex".to_string(),
            title: "A useful session".to_string(),
            status: "created".to_string(),
            exit_code: None,
            archived_at: None,
            created_at: "2026-04-27T06:00:00Z".to_string(),
            updated_at: "2026-04-27T06:00:00Z".to_string(),
            conversation_id: None,
            familiar_id: None,
            execution_binding: None,
            labels: Vec::new(),
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        };

        let widths = PlainSessionColumnWidths::for_sessions(std::slice::from_ref(&session));

        assert_eq!(
            format_session_line(&session, widths),
            "550e8400-e29b-41d4-a716-446655440000 created    codex    active   A useful session"
        );
    }

    #[test]
    fn render_sessions_json_prints_client_friendly_session_array() -> Result<()> {
        let session = store::SessionRecord {
            id: "session-1".to_string(),
            project_root: "/tmp/project".to_string(),
            harness: "codex".to_string(),
            title: "Demo loop".to_string(),
            status: "running".to_string(),
            exit_code: None,
            archived_at: None,
            created_at: "2026-05-14T07:00:00Z".to_string(),
            updated_at: "2026-05-14T07:00:01Z".to_string(),
            conversation_id: None,
            familiar_id: None,
            execution_binding: None,
            labels: Vec::new(),
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        };

        let rendered = render_sessions_json(&[session])?;
        let body: serde_json::Value = serde_json::from_str(&rendered)?;

        assert_eq!(body["sessions"][0]["id"], "session-1");
        assert_eq!(body["sessions"][0]["project_root"], "/tmp/project");
        assert_eq!(body["sessions"][0]["harness"], "codex");
        assert_eq!(body["sessions"][0]["status"], "running");
        Ok(())
    }

    #[test]
    fn session_browser_frame_shows_context_actions_and_no_copy_paste_id_prompt() {
        let sessions = vec![test_session_record(
            "session-alpha-1234567890",
            "completed",
            "codex",
            "Fix the failing tests before demo",
            None,
        )];

        let frame = render_session_browser_frame_plain(&sessions, 0, 0);

        assert!(frame.contains("Session browser"));
        assert!(frame.contains("Fix the failing tests"));
        assert!(frame.contains("completed"));
        assert!(frame.contains("codex"));
        assert!(frame.contains("Actions"));
        assert!(frame.contains("View Log"));
        assert!(frame.contains("Archive"));
        assert!(frame.contains("Sacrifice"));
        assert!(frame.contains("session-alpha"));
        assert!(!frame.contains("<session-id>"));
    }

    #[test]
    fn session_browser_actions_are_contextual_for_archived_sessions() {
        let sessions = [test_session_record(
            "archived-session-123456",
            "completed",
            "claude",
            "Polish the UI",
            Some("2026-05-08T07:00:00Z"),
        )];

        let actions = session_browser_actions(&sessions[0]);

        assert!(actions.iter().any(|action| action.label == "Summon"));
        assert!(!actions.iter().any(|action| action.label == "Archive"));
    }

    #[test]
    fn session_browser_primary_action_uses_human_labels() {
        let running = test_session_record(
            "running-session-123",
            RUNNING_SESSION_STATUS,
            "codex",
            "Live agent",
            None,
        );
        let completed = test_session_record(
            "completed-session-123",
            "completed",
            "codex",
            "Past agent",
            None,
        );

        assert_eq!(session_browser_actions(&running)[0].label, "Rejoin");
        assert_eq!(session_browser_actions(&completed)[0].label, "View Log");
    }

    #[test]
    fn session_browser_maps_click_rows_to_sessions_and_actions() {
        assert_eq!(
            session_browser_session_row_to_index(SESSION_BROWSER_FIRST_SESSION_ROW, 3, 3),
            Some(0)
        );
        assert_eq!(
            session_browser_session_row_to_index(SESSION_BROWSER_FIRST_SESSION_ROW + 2, 3, 3),
            Some(2)
        );
        assert_eq!(
            session_browser_action_row_to_index(
                SESSION_BROWSER_FIRST_SESSION_ROW + 3 + 8,
                3,
                false,
                4,
            ),
            Some(0)
        );
    }

    fn test_session_record(
        id: &str,
        status: &str,
        harness: &str,
        title: &str,
        archived_at: Option<&str>,
    ) -> store::SessionRecord {
        store::SessionRecord {
            id: id.to_string(),
            project_root: "/tmp/project".to_string(),
            harness: harness.to_string(),
            title: title.to_string(),
            status: status.to_string(),
            exit_code: None,
            archived_at: archived_at.map(ToOwned::to_owned),
            created_at: "2026-05-08T07:00:00Z".to_string(),
            updated_at: "2026-05-08T07:05:00Z".to_string(),
            conversation_id: None,
            familiar_id: None,
            execution_binding: None,
            labels: Vec::new(),
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        }
    }

    #[test]
    fn tui_opt_in_requires_an_explicit_true_value() {
        // Exercises the pure predicate instead of mutating the TUI opt-in in
        // the process env: tests run multi-threaded by default, so unguarded
        // set_var/remove_var races with every other env read in the binary.
        assert!(tui_opt_in_enabled(Some("1")));
        assert!(tui_opt_in_enabled(Some("true")));
        assert!(!tui_opt_in_enabled(Some("0")));
        assert!(!tui_opt_in_enabled(Some("TRUE")));
        assert!(!tui_opt_in_enabled(Some("")));
        assert!(!tui_opt_in_enabled(None));
    }

    #[test]
    fn missing_coven_code_error_includes_install_instructions() {
        // The error message is the primary onboarding surface when the engine
        // is absent, so it must lead with the unified command and mention the
        // fallback script and the legacy escape hatch.
        let msg = missing_coven_code_error_message(TargetShell::Posix);
        assert!(msg.contains("coven engine install"));
        assert!(msg.contains("install.sh"));
        assert!(msg.contains("COVEN_LEGACY_TUI=1"));
    }

    #[test]
    fn missing_coven_code_error_includes_windows_powershell_instructions() {
        let msg = missing_coven_code_error_message(TargetShell::PowerShell);

        assert!(msg.contains("coven engine install"));
        assert!(msg.contains("irm https://github.com/OpenCoven/coven-code/releases/latest/download/install.ps1 | iex"));
        assert!(msg.contains("$env:COVEN_LEGACY_TUI = \"1\""));
        assert!(msg.contains("Remove-Item Env:COVEN_LEGACY_TUI"));
        assert!(!msg.contains("install.sh | bash"));
    }

    fn sample_daemon_status() -> daemon::DaemonStatus {
        daemon::DaemonStatus {
            pid: 4242,
            started_at: "2026-01-01T00:00:00Z".to_string(),
            socket: "/tmp/coven.sock".to_string(),
            process_creation_time: None,
        }
    }

    #[test]
    fn daemon_status_json_reports_running_daemon() {
        let state = daemon::DaemonStatusState::Running(sample_daemon_status());
        let body = render_daemon_status_json(Some(&state)).expect("render");
        let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");

        assert_eq!(value["status"], "running");
        assert_eq!(value["ok"], true);
        assert_eq!(value["pid"], 4242);
        assert_eq!(value["socket"], "/tmp/coven.sock");
        assert_eq!(value["started_at"], "2026-01-01T00:00:00Z");
    }

    #[test]
    fn daemon_status_json_reports_stale_daemon() {
        let state = daemon::DaemonStatusState::Stale(sample_daemon_status());
        let body = render_daemon_status_json(Some(&state)).expect("render");
        let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");

        assert_eq!(value["status"], "stale");
        assert_eq!(value["ok"], false);
        assert_eq!(value["pid"], 4242);
    }

    #[test]
    fn daemon_status_json_reports_stopped_daemon_with_null_fields() {
        let body = render_daemon_status_json(None).expect("render");
        let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");

        assert_eq!(value["status"], "stopped");
        assert_eq!(value["ok"], false);
        assert_eq!(value["pid"], serde_json::Value::Null);
        assert_eq!(value["socket"], serde_json::Value::Null);
        assert_eq!(value["started_at"], serde_json::Value::Null);
    }

    #[test]
    fn engine_offer_requires_a_complete_answer() -> io::Result<()> {
        for answer in ["", " ", "y", "yes", "n\n", "no\r\n", "maybe\n"] {
            assert!(
                !confirm_engine_install(answer.as_bytes(), io::sink())?,
                "{answer:?}"
            );
        }
        for answer in ["\n", "\r\n", "Y\n", "yes\r\n"] {
            assert!(
                confirm_engine_install(answer.as_bytes(), io::sink())?,
                "{answer:?}"
            );
        }
        let invalid: &[u8] = &[0xff, b'\n'];
        assert!(confirm_engine_install(invalid, io::sink()).is_err());
        let mut input = &b"yes\n"[..];
        let broken = &mut [0_u8; 0][..];
        assert!(confirm_engine_install(&mut input, broken).is_err());
        assert_eq!(input, b"yes\n");
        Ok(())
    }

    #[test]
    fn auto_install_only_offered_interactively() {
        assert!(should_offer_auto_install(false, true, true, true, false));
        assert!(!should_offer_auto_install(false, false, true, true, false)); // piped stdin
        assert!(!should_offer_auto_install(false, true, false, true, false)); // piped stdout
        assert!(!should_offer_auto_install(false, true, true, false, false)); // hidden prompt
        assert!(!should_offer_auto_install(true, true, true, true, false)); // already installed
        assert!(!should_offer_auto_install(false, true, true, true, true)); // opt-out
    }

    #[test]
    fn passthrough_subcommands_are_registered_and_unique() {
        // Drives off the real Cli definition so it can't silently rot as commands
        // are added. clap guarantees subcommand-name uniqueness at construction
        // (Cli::command() would panic on a duplicate), so asserting each passthrough
        // resolves to exactly one registered subcommand catches an accidental
        // rename or a collision with a future coven-owned command.
        use clap::CommandFactory;
        let cmd = Cli::command();
        let names: Vec<String> = cmd
            .get_subcommands()
            .map(|s| s.get_name().to_string())
            .collect();
        for passthrough in ["auth", "models", "acp", "code"] {
            assert_eq!(
                names.iter().filter(|n| n.as_str() == passthrough).count(),
                1,
                "passthrough `{passthrough}` must be exactly one registered subcommand"
            );
        }
    }

    // --- Engine contract tests (see docs/ENGINE-CONTRACT.md) ---
    // These run only when COVEN_ENGINE_BIN points at a real engine binary (set in
    // CI after `coven engine install`); otherwise they skip so unit CI stays
    // hermetic. Filter with: cargo test contract
    fn contract_engine_bin() -> Option<std::path::PathBuf> {
        std::env::var_os("COVEN_ENGINE_BIN").map(std::path::PathBuf::from)
    }

    #[test]
    fn contract_version_output_parses() {
        let Some(bin) = contract_engine_bin() else {
            eprintln!("contract: skipped (COVEN_ENGINE_BIN unset)");
            return;
        };
        let out = std::process::Command::new(&bin)
            .arg("--version")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "contract v1 §2: --version must exit 0"
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            crate::engine::parse_version_output(&text).is_some(),
            "contract v1 §2: --version must print `coven-code <semver>`, got {text:?}"
        );
    }

    #[test]
    fn contract_auth_status_json_is_machine_readable() {
        let Some(bin) = contract_engine_bin() else {
            eprintln!("contract: skipped (COVEN_ENGINE_BIN unset)");
            return;
        };
        let out = std::process::Command::new(&bin)
            .args(["auth", "status", "--json"])
            .output()
            .unwrap();
        // Contract v1 §8: exit 0 (logged in) or 1 (not); stdout is JSON either way.
        assert!(
            matches!(out.status.code(), Some(0) | Some(1)),
            "contract v1 §8: auth status --json exit must be 0 or 1, got {:?}",
            out.status.code()
        );
        let json: serde_json::Value = serde_json::from_slice(&out.stdout)
            .expect("contract v1 §8: auth status --json must emit valid JSON");
        assert!(
            json.get("loggedIn").and_then(|v| v.as_bool()).is_some(),
            "contract v1 §8: auth status --json must include a boolean `loggedIn`"
        );
    }

    #[test]
    fn contract_print_flags_are_accepted() {
        let Some(bin) = contract_engine_bin() else {
            eprintln!("contract: skipped (COVEN_ENGINE_BIN unset)");
            return;
        };
        // No creds in CI: assert argument acceptance + structured behavior, NOT model
        // output. A clap usage error is exit 2 — that would be a contract break.
        let out = std::process::Command::new(&bin)
            .args([
                "--print",
                "ping",
                "--output-format",
                "json",
                "--max-turns",
                "1",
            ])
            .output()
            .unwrap();
        assert_ne!(
            out.status.code(),
            Some(2),
            "contract v1 §3: --print/--output-format/--max-turns must be accepted flags"
        );
    }

    fn make_harness(id: &str, available: bool) -> harness::HarnessSummary {
        harness::HarnessSummary {
            id: id.to_string(),
            label: id.to_string(),
            executable: id.to_string(),
            available,
            install_hint: String::new(),
            capabilities: coven_runtime_spec::Capabilities::BASELINE,
            run_budget: None,
            source: "built-in".to_string(),
            manifest_path: None,
        }
    }

    #[test]
    fn pick_default_harness_prefers_coven_code_over_codex_and_claude() {
        let all_available = vec![
            make_harness(engine::ENGINE_HARNESS_ID, true),
            make_harness("codex", true),
            make_harness("claude", true),
        ];
        assert_eq!(
            pick_default_harness(&all_available).as_deref(),
            Some(engine::ENGINE_HARNESS_ID),
            "coven-code must win when all three are available"
        );
    }

    #[test]
    fn pick_default_harness_falls_back_to_codex_when_coven_code_unavailable() {
        let harnesses = vec![
            make_harness(engine::ENGINE_HARNESS_ID, false),
            make_harness("codex", true),
            make_harness("claude", true),
        ];
        assert_eq!(
            pick_default_harness(&harnesses).as_deref(),
            Some("codex"),
            "codex is the next fallback when coven-code is unavailable"
        );
    }

    #[test]
    fn pick_default_harness_falls_back_to_claude_as_last_resort() {
        let harnesses = vec![
            make_harness(engine::ENGINE_HARNESS_ID, false),
            make_harness("codex", false),
            make_harness("claude", true),
        ];
        assert_eq!(
            pick_default_harness(&harnesses).as_deref(),
            Some("claude"),
            "claude is the final fallback"
        );
    }

    #[test]
    fn pick_default_harness_returns_none_when_all_unavailable() {
        let harnesses = vec![
            make_harness(engine::ENGINE_HARNESS_ID, false),
            make_harness("codex", false),
            make_harness("claude", false),
        ];
        assert_eq!(
            pick_default_harness(&harnesses),
            None,
            "None when no harness is available"
        );
    }

    #[test]
    fn patch_default_harness_falls_back_to_copilot() {
        // Copilot is a bundled supported harness, so a machine that only has
        // Copilot installed must still get a `coven patch` default instead of
        // "no supported harness is available".
        let harnesses = vec![
            make_harness("codex", false),
            make_harness("claude", false),
            make_harness("copilot", true),
        ];
        assert_eq!(
            pick_patch_default_harness(&harnesses).map(|id| id.as_str().to_string()),
            Some("copilot".to_string()),
            "copilot must be an auto-selectable patch default"
        );
    }

    #[test]
    fn patch_default_harness_prefers_codex_then_claude_then_copilot() {
        let all_available = vec![
            make_harness("codex", true),
            make_harness("claude", true),
            make_harness("copilot", true),
        ];
        assert_eq!(
            pick_patch_default_harness(&all_available).map(|id| id.as_str().to_string()),
            Some("codex".to_string())
        );

        let no_codex = vec![
            make_harness("codex", false),
            make_harness("claude", true),
            make_harness("copilot", true),
        ];
        assert_eq!(
            pick_patch_default_harness(&no_codex).map(|id| id.as_str().to_string()),
            Some("claude".to_string())
        );
    }

    #[test]
    fn patch_does_not_auto_select_an_adapter_recipe() {
        // Adapter recipes stay opt-in: available or not, they are never picked
        // for the user, only named explicitly with `--harness`.
        let harnesses = vec![
            make_harness("codex", false),
            make_harness("claude", false),
            make_harness("copilot", false),
            make_harness("hermes", true),
        ];
        assert_eq!(
            pick_patch_default_harness(&harnesses).map(|id| id.as_str().to_string()),
            None,
            "an installed adapter recipe must not become the implicit patch default"
        );
    }

    #[test]
    fn patch_harness_help_matches_the_ids_patch_accepts() {
        use clap::CommandFactory;

        // The help promised `copilot` while the parser rejected it. Keep the
        // advertised set and the auto-selected set in one place so they cannot
        // drift apart again.
        let mut cmd = Cli::command();
        let patch = cmd
            .find_subcommand_mut("patch")
            .expect("patch subcommand exists");
        let help = patch.render_long_help().to_string();
        for id in PATCH_DEFAULT_HARNESS_PREFERENCE {
            assert!(
                help.contains(id),
                "patch --harness help must name `{id}`:\n{help}"
            );
        }
        assert!(
            help.contains("coven adapter list"),
            "patch --harness help must point at installed adapter recipes:\n{help}"
        );
    }

    // --- credentials_lines unit tests ---

    fn make_harness_with_hint(
        id: &str,
        available: bool,
        install_hint: &str,
    ) -> harness::HarnessSummary {
        harness::HarnessSummary {
            id: id.to_string(),
            label: id.to_string(),
            executable: id.to_string(),
            available,
            install_hint: install_hint.to_string(),
            capabilities: coven_runtime_spec::Capabilities::BASELINE,
            run_budget: None,
            source: "built-in".to_string(),
            manifest_path: None,
        }
    }

    #[test]
    fn credentials_lines_engine_configured_does_not_claim_a_provider_turn() {
        let lines = credentials_lines(Some(Some(true)), &[]);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("authentication configured"),
            "got: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("provider turn not verified"),
            "got: {}",
            lines[0]
        );
        assert!(lines[0].contains("[--]"), "got: {}", lines[0]);
        assert!(!lines[0].contains("logged in"), "got: {}", lines[0]);
    }

    #[test]
    fn credentials_lines_engine_not_configured() {
        let lines = credentials_lines(Some(Some(false)), &[]);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("authentication not configured"),
            "got: {}",
            lines[0]
        );
        assert!(lines[0].contains("ANTHROPIC_API_KEY"), "got: {}", lines[0]);
        assert!(lines[0].contains("Claude Code"), "got: {}", lines[0]);
        assert!(lines[0].contains("[--]"), "got: {}", lines[0]);
        assert!(
            !lines[0].contains("[!!]"),
            "non-blocking auth guidance must not look like a blocking failure: {}",
            lines[0]
        );
    }

    #[test]
    fn every_auth_setup_hint_is_a_runnable_command() {
        // doctor renders this hint inside backticks. Adapter harnesses used to
        // land on the prose fallback "see harness docs", which reads as a
        // command that does not exist.
        assert_eq!(auth_setup_hint_for_harness("codex"), "coven setup codex");
        assert_eq!(auth_setup_hint_for_harness("claude"), "coven setup claude");
        assert_eq!(
            auth_setup_hint_for_harness("copilot"),
            "coven setup copilot"
        );
        for id in ["grok", "hermes", "opencode", "some-local-adapter"] {
            let hint = auth_setup_hint_for_harness(id);
            assert_eq!(hint, format!("coven adapter doctor {id}"));
            assert!(
                !hint.contains("see harness docs"),
                "hint must be runnable, got: {hint}"
            );
        }
    }

    #[test]
    fn missing_harness_next_steps_use_guided_setup() {
        let steps = doctor_next_steps(None);
        for command in [
            "Codex: coven setup codex",
            "Claude Code: coven setup claude",
            "GitHub Copilot CLI: coven setup copilot",
        ] {
            assert!(
                steps.iter().any(|step| step == command),
                "missing {command}"
            );
        }
        let rendered = steps.join("\n");
        assert!(!rendered.contains("codex login"));
        assert!(!rendered.contains("claude auth login"));
        assert!(!rendered.contains("copilot login"));
    }

    #[test]
    fn credentials_line_for_an_adapter_harness_offers_adapter_doctor() {
        let lines = credentials_lines(None, &[make_harness_with_hint("hermes", true, "")]);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("`coven adapter doctor hermes`")),
            "got: {lines:#?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("see harness docs")),
            "got: {lines:#?}"
        );
    }

    #[test]
    fn auth_login_requires_a_nonempty_oauth_client_id() {
        let args = vec![OsString::from("login")];
        assert!(auth_login_requested(&args));
        assert!(!configured_oauth_client_id(None));
        assert!(!configured_oauth_client_id(Some(OsStr::new("   "))));
        assert!(configured_oauth_client_id(Some(OsStr::new("client-id"))));
    }

    #[test]
    fn auth_passthrough_only_blocks_the_anthropic_login_subcommand() {
        assert!(!auth_login_requested(&[]));
        assert!(!auth_login_requested(&[OsString::from("status")]));
        assert!(!auth_login_requested(&[OsString::from("--help")]));
    }

    #[test]
    fn auth_login_help_lists_login_options() {
        assert!(auth_login_requested(&[
            OsString::from("login"),
            OsString::from("--help"),
        ]));
        assert!(auth_help_requested(&[
            OsString::from("login"),
            OsString::from("--help"),
        ]));
        assert!(auth_help_requested(&[
            OsString::from("login"),
            OsString::from("-h"),
        ]));
        let help = login_usage();
        assert!(help.contains("Usage: coven auth login"));
        assert!(help.contains(COVEN_CODE_ANTHROPIC_OAUTH_CLIENT_ID));
        assert!(help.contains("--console"));
        assert!(help.contains("--label"));
    }

    #[test]
    fn missing_oauth_client_message_lists_supported_auth_paths() {
        let message = anthropic_oauth_client_id_required_message();
        assert!(message.contains(COVEN_CODE_ANTHROPIC_OAUTH_CLIENT_ID));
        assert!(message.contains("ANTHROPIC_API_KEY"));
        assert!(message.contains("coven run claude"));
        assert!(message.contains("coven code codex login"));
    }

    #[test]
    fn credentials_lines_engine_auth_unavailable() {
        let lines = credentials_lines(Some(None), &[]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("status unavailable"), "got: {}", lines[0]);
        assert!(
            lines[0].contains("provider turn not verified"),
            "got: {}",
            lines[0]
        );
        assert!(lines[0].contains("[--]"), "got: {}", lines[0]);
    }

    #[test]
    fn engine_auth_summary_requires_consistent_contract_output() {
        let configured =
            parse_engine_auth_summary(Some(0), r#"{"loggedIn":true,"account":"private-sentinel"}"#);
        assert_eq!(configured, Some(true));
        assert!(
            credentials_lines(Some(configured), &[])
                .iter()
                .all(|line| !line.contains("private-sentinel")),
            "Doctor must reduce engine output to the boolean boundary"
        );
        assert_eq!(
            parse_engine_auth_summary(Some(1), r#"{"loggedIn":false}"#),
            Some(false)
        );
        assert_eq!(
            parse_engine_auth_summary(Some(1), r#"{"loggedIn":true}"#),
            None,
            "a contradictory exit status must not be presented as authenticated"
        );
        assert_eq!(
            parse_engine_auth_summary(Some(0), r#"{"loggedIn":"yes"}"#),
            None
        );
        assert_eq!(parse_engine_auth_summary(Some(0), "not-json"), None);
        assert_eq!(
            parse_engine_auth_summary(Some(2), r#"{"loggedIn":false}"#),
            None,
            "non-contract exit codes must report auth status as unavailable"
        );
        assert_eq!(
            parse_engine_auth_summary(None, r#"{"loggedIn":true}"#),
            None
        );
    }

    #[test]
    fn engine_auth_summary_returns_unavailable_when_spawn_fails() {
        let temp_dir = tempfile::tempdir().expect("temporary directory");
        let missing = temp_dir.path().join(if cfg!(windows) {
            "missing-coven-code.exe"
        } else {
            "missing-coven-code"
        });
        assert_eq!(
            engine_auth_summary(
                &missing,
                std::time::Instant::now() + std::time::Duration::from_secs(5)
            ),
            None
        );
    }

    #[test]
    fn credentials_lines_engine_missing() {
        let lines = credentials_lines(None, &[]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("missing"), "got: {}", lines[0]);
        assert!(lines[0].contains("[!!]"), "got: {}", lines[0]);
    }

    // --- doctor report/check unit tests ---

    #[test]
    fn doctor_prose_line_escapes_controls_and_preserves_printable_unicode() {
        assert_eq!(
            doctor_prose_line("safe\t\n\r\u{1b}\u{009b} —"),
            r"safe\u{9}\u{a}\u{d}\u{1b}\u{9b} —"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_json_redactor_rejects_unix_root_replacements() {
        let mut report = make_doctor_report();
        report.home = PathBuf::from("/");
        report.repos.push(DoctorRepoReport {
            name: "root".to_string(),
            path: PathBuf::from("/"),
            config_path: PathBuf::from("/tmp/repos.toml"),
            ok: true,
        });

        let redactor = DoctorJsonPathRedactor::new(&report);
        assert!(
            redactor.replacements.iter().all(|(path, _)| path != "/"),
            "the Unix filesystem root must never become a global replacement"
        );
        assert_eq!(redactor.text("/var/lib/coven"), "/var/lib/coven");
        let root_check = doctor_checks(&report)
            .into_iter()
            .find(|check| check.id == "repo:root")
            .expect("root repository check");
        assert_eq!(root_check.message, "<repo>");
    }

    #[cfg(windows)]
    #[test]
    fn doctor_json_redactor_rejects_windows_drive_and_unc_roots() {
        let mut drive_report = make_doctor_report();
        drive_report.home = PathBuf::from(r"C:\");
        drive_report.repos.push(DoctorRepoReport {
            name: "drive-root".to_string(),
            path: PathBuf::from(r"C:\"),
            config_path: PathBuf::from(r"C:\repos.toml"),
            ok: true,
        });
        let drive_redactor = DoctorJsonPathRedactor::new(&drive_report);
        assert!(
            drive_redactor
                .replacements
                .iter()
                .all(|(path, _)| path != r"C:\"),
            "a Windows drive root must never become a global replacement"
        );
        assert_eq!(
            drive_redactor.text(r"C:\Users\example\project"),
            r"C:\Users\example\project"
        );
        let drive_check = doctor_checks(&drive_report)
            .into_iter()
            .find(|check| check.id == "repo:drive-root")
            .expect("drive-root repository check");
        assert_eq!(drive_check.message, "<repo>");

        let mut unc_report = make_doctor_report();
        unc_report.home = PathBuf::from(r"\\server\share\");
        unc_report.repos.push(DoctorRepoReport {
            name: "unc-root".to_string(),
            path: PathBuf::from(r"\\server\share\"),
            config_path: PathBuf::from(r"\\server\share\repos.toml"),
            ok: true,
        });
        let unc_redactor = DoctorJsonPathRedactor::new(&unc_report);
        assert!(
            unc_redactor
                .replacements
                .iter()
                .all(|(path, _)| path != r"\\server\share\"),
            "a UNC share root must never become a global replacement"
        );
        assert_eq!(
            unc_redactor.text(r"\\server\share\project"),
            r"\\server\share\project"
        );
        let unc_check = doctor_checks(&unc_report)
            .into_iter()
            .find(|check| check.id == "repo:unc-root")
            .expect("UNC-root repository check");
        assert_eq!(unc_check.message, "<repo>");
    }

    #[test]
    fn doctor_json_redacts_relative_daemon_socket_without_broad_replacement() {
        let mut report = make_doctor_report();
        let private_hash = "0123456789abcdef0123456789abcdef";
        let socket = format!("coven-daemon-{private_hash}.sock");
        report.daemon = Some(daemon::DaemonStatusState::Running(daemon::DaemonStatus {
            pid: 42,
            started_at: "2026-01-01T00:00:00Z".to_string(),
            socket: socket.clone(),
            process_creation_time: None,
        }));

        let redactor = DoctorJsonPathRedactor::new(&report);
        assert_eq!(
            redactor.text(format!("socket={socket}")),
            format!("socket={socket}"),
            "relative paths must not become broad substring replacements"
        );

        let body = doctor_json_body(&report);
        let daemon = body["checks"]
            .as_array()
            .expect("checks array")
            .iter()
            .find(|check| check["id"] == "daemon")
            .expect("daemon check");
        assert_eq!(
            daemon["message"],
            "running (pid 42, socket <daemon-socket>)"
        );
        let serialized = body.to_string();
        assert!(!serialized.contains(private_hash));
        assert!(!serialized.contains(&socket));
    }

    #[test]
    fn doctor_connection_observations_are_coarse_and_do_not_change_authority_health() {
        use mobile_memory::transport::connection::{ConnectionState, ConnectionStatus, Transport};
        let mut report = make_doctor_report();
        let healthy = report.healthy();
        for state in [
            ConnectionState::Offline,
            ConnectionState::Connecting,
            ConnectionState::Authenticating,
            ConnectionState::Online,
        ] {
            report.mobile_relay_connection = Some(ConnectionStatus {
                state,
                transport: Transport::Relay,
            });
            report.mobile_direct_connection = Some(ConnectionStatus {
                state,
                transport: Transport::Direct,
            });
            let body = doctor_json_body(&report);
            assert_eq!(body["ok"], healthy);
            assert_eq!(body["mobileDirectConnection"].as_object().unwrap().len(), 2);
            assert_eq!(body["mobileDirectConnection"]["transport"], "direct");
            let connection = body["mobileRelayConnection"].as_object().unwrap();
            assert_eq!(connection.len(), 2);
            assert!(connection.contains_key("state"));
            assert_eq!(connection["transport"], "relay");
        }
        report.mobile_relay_connection = None;
        report.mobile_direct_connection = None;
        assert!(doctor_json_body(&report)["mobileRelayConnection"].is_null());
        assert!(doctor_json_body(&report)["mobileDirectConnection"].is_null());
    }

    fn make_doctor_report() -> DoctorReport {
        DoctorReport {
            mobile_relay_connection: None,
            mobile_direct_connection: None,
            home: PathBuf::from("/tmp/coven-home"),
            store: store::diagnostics::StoreReadability::Healthy,
            project_root: Some(PathBuf::from("/tmp/project")),
            daemon: Some(daemon::DaemonStatusState::Running(daemon::DaemonStatus {
                pid: 42,
                started_at: "2026-01-01T00:00:00Z".to_string(),
                socket: "/tmp/coven-home/coven.sock".to_string(),
                process_creation_time: None,
            })),
            repos: vec![],
            harnesses: vec![make_harness_with_hint("codex", true, "npm i -g codex")],
            engine: Some(DoctorEngineReport {
                path: PathBuf::from("/usr/local/bin/coven-code"),
                source_label: "managed install".to_string(),
                version: Some(engine::MIN_ENGINE_VERSION),
                other_on_path: None,
            }),
            engine_auth: Some(Some(true)),
            familiars_manifest: PathBuf::from("/tmp/coven-home/familiars.toml"),
            familiars: Ok(vec![]),
            orders_registry: PathBuf::from("/tmp/coven-home/orders.toml"),
            orders: familiar_orders::OrdersStatus::NotInstalled,
            default_harness: Some("codex".to_string()),
        }
    }

    /// The JSON `ok` field is derived from check statuses while the exit code
    /// derives from `healthy()`; they must agree for every failure mode.
    #[test]
    fn doctor_names_a_socket_path_too_long_to_bind() {
        let mut stopped = make_doctor_report();
        stopped.daemon = None;
        let check = |report: &DoctorReport| {
            doctor_checks(report)
                .into_iter()
                .find(|check| check.id == "daemon")
                .unwrap()
        };
        let plain = check(&stopped);
        assert_eq!(plain.status, "warn");
        assert_eq!(plain.hint.as_deref(), Some("run: coven daemon start"));

        stopped.home = PathBuf::from(format!("/tmp/{}", "h".repeat(200)));
        let long = check(&stopped);
        if cfg!(unix) {
            assert_eq!(long.status, "fail");
            assert!(long.message.starts_with("not running, and its socket path is 216 bytes; Unix sockets here allow at most "), "{}", long.message);
            assert_eq!(
                long.hint.as_deref(),
                Some("set COVEN_HOME to a shorter directory")
            );
            assert!(!stopped.healthy());
        } else {
            assert_eq!(long.status, "warn");
        }
    }

    #[test]
    fn doctor_checks_fail_statuses_match_healthy() {
        let healthy = make_doctor_report();
        assert!(healthy.healthy());

        let mut stale_daemon = make_doctor_report();
        stale_daemon.daemon = Some(daemon::DaemonStatusState::Stale(daemon::DaemonStatus {
            pid: 42,
            started_at: "2026-01-01T00:00:00Z".to_string(),
            socket: "/tmp/coven-home/coven.sock".to_string(),
            process_creation_time: None,
        }));

        let mut bad_repo = make_doctor_report();
        bad_repo.repos.push(DoctorRepoReport {
            name: "openclaw".to_string(),
            path: PathBuf::from("/does/not/exist"),
            config_path: PathBuf::from("/tmp/settings.json"),
            ok: false,
        });

        let mut no_harness = make_doctor_report();
        no_harness.harnesses = vec![make_harness_with_hint("codex", false, "npm i -g codex")];

        let mut no_engine = make_doctor_report();
        no_engine.engine = None;
        no_engine.engine_auth = None;

        let mut old_engine = make_doctor_report();
        old_engine.engine.as_mut().unwrap().version = Some((0, 0, 1));

        let mut unknown_engine_version = make_doctor_report();
        unknown_engine_version.engine.as_mut().unwrap().version = None;

        let mut invalid_orders = make_doctor_report();
        invalid_orders.orders =
            familiar_orders::OrdersStatus::Invalid(vec!["familiar cody declares no order".into()]);

        let mut uninstalled_orders = make_doctor_report();
        uninstalled_orders.familiars = Err("unreadable".to_string());

        let mut missing_store = make_doctor_report();
        missing_store.store = store::diagnostics::StoreReadability::Missing;

        let mut busy_store = make_doctor_report();
        busy_store.store = store::diagnostics::StoreReadability::Diagnosed(
            store::diagnostics::StoreDiagnosticClass::Busy,
        );

        let mut not_a_db_store = make_doctor_report();
        not_a_db_store.store = store::diagnostics::StoreReadability::Diagnosed(
            store::diagnostics::StoreDiagnosticClass::NotADatabase,
        );

        let mut corrupt_store = make_doctor_report();
        corrupt_store.store = store::diagnostics::StoreReadability::Diagnosed(
            store::diagnostics::StoreDiagnosticClass::Corrupt,
        );

        let mut permission_denied_store = make_doctor_report();
        permission_denied_store.store = store::diagnostics::StoreReadability::Diagnosed(
            store::diagnostics::StoreDiagnosticClass::PermissionDenied,
        );

        let mut unreadable_store = make_doctor_report();
        unreadable_store.store = store::diagnostics::StoreReadability::Diagnosed(
            store::diagnostics::StoreDiagnosticClass::Unreadable,
        );

        for (label, report) in [
            ("invalid orders", &invalid_orders),
            ("orders not installed", &uninstalled_orders),
            ("healthy", &healthy),
            ("missing store", &missing_store),
            ("busy store", &busy_store),
            ("not-a-database store", &not_a_db_store),
            ("corrupt store", &corrupt_store),
            ("permission-denied store", &permission_denied_store),
            ("unreadable store", &unreadable_store),
            ("stale daemon", &stale_daemon),
            ("bad repo", &bad_repo),
            ("no harness", &no_harness),
            ("no engine", &no_engine),
            ("old engine", &old_engine),
            ("unknown engine version", &unknown_engine_version),
        ] {
            let checks = doctor_checks(report);
            let ok = checks.iter().all(|check| check.status != "fail");
            assert_eq!(
                ok,
                report.healthy(),
                "{label}: check statuses disagree with healthy()"
            );
        }
    }

    #[test]
    fn doctor_store_check_separates_missing_busy_and_unreadable_and_suppresses_start_hint() {
        let find_check = |report: &DoctorReport, id: &str| {
            doctor_checks(report)
                .into_iter()
                .find(|check| check.id == id)
                .expect("expected doctor check")
        };

        let mut stopped_healthy = make_doctor_report();
        stopped_healthy.daemon = None;
        assert_eq!(find_check(&stopped_healthy, "store").status, "pass");
        assert_eq!(
            find_check(&stopped_healthy, "daemon").hint.as_deref(),
            Some("run: coven daemon start")
        );

        let mut stopped_missing = make_doctor_report();
        stopped_missing.daemon = None;
        stopped_missing.store = store::diagnostics::StoreReadability::Missing;
        assert!(stopped_missing.healthy());
        assert_eq!(find_check(&stopped_missing, "store").status, "pass");
        assert_eq!(
            find_check(&stopped_missing, "daemon").hint.as_deref(),
            Some("run: coven daemon start")
        );

        let mut stopped_busy = make_doctor_report();
        stopped_busy.daemon = None;
        stopped_busy.store = store::diagnostics::StoreReadability::Diagnosed(
            store::diagnostics::StoreDiagnosticClass::Busy,
        );
        assert!(stopped_busy.healthy());
        let busy_check = find_check(&stopped_busy, "store");
        assert_eq!(busy_check.status, "warn");
        assert!(busy_check.message.contains("SQLite error 5"));
        assert!(busy_check
            .hint
            .as_deref()
            .is_some_and(|hint| hint.contains("coven daemon status")));

        for class in [
            store::diagnostics::StoreDiagnosticClass::NotADatabase,
            store::diagnostics::StoreDiagnosticClass::Corrupt,
            store::diagnostics::StoreDiagnosticClass::PermissionDenied,
            store::diagnostics::StoreDiagnosticClass::Unreadable,
        ] {
            let mut report = make_doctor_report();
            report.daemon = None;
            report.store = store::diagnostics::StoreReadability::Diagnosed(class);
            assert!(!report.healthy(), "{class:?} must make doctor unhealthy");
            let store_check = find_check(&report, "store");
            assert_eq!(store_check.status, "fail");
            assert!(
                store_check
                    .hint
                    .as_deref()
                    .is_some_and(|hint| hint.contains("preserve coven.sqlite3")),
                "{class:?}: {:?}",
                store_check.hint
            );
            let daemon_check = find_check(&report, "daemon");
            assert_eq!(daemon_check.status, "warn");
            assert_ne!(
                daemon_check.hint.as_deref(),
                Some("run: coven daemon start"),
                "doctor must not recommend starting the daemon when the store is confirmed unreadable"
            );
            let body = doctor_json_body(&report);
            assert_eq!(body["ok"], serde_json::json!(false));
            assert_eq!(body["blocking"], serde_json::json!(true));
            assert!(!body.to_string().contains("/tmp/"));
        }
    }

    #[test]
    fn doctor_orders_check_warns_until_installed_and_fails_when_broken() {
        let orders_check = |report: &DoctorReport| {
            doctor_checks(report)
                .into_iter()
                .find(|check| check.id == "orders")
                .expect("orders check")
        };

        // No familiars: nothing to order, so an absent registry passes.
        let empty = make_doctor_report();
        let check = orders_check(&empty);
        assert_eq!(check.status, "pass");
        assert_eq!(check.message, "not installed (<orders-registry>)");

        // Familiars but no registry: a warning, never a failure.
        let mut unordered = make_doctor_report();
        unordered.familiars = Err("unreadable".to_string());
        let check = orders_check(&unordered);
        assert_eq!(check.status, "warn");
        assert_eq!(check.message, "not installed (<orders-registry>)");
        assert_eq!(check.hint.as_deref(), Some(ORDERS_NOT_INSTALLED_HINT));
        assert!(unordered.healthy());

        let mut valid = make_doctor_report();
        valid.orders = familiar_orders::OrdersStatus::Valid(familiar_orders::OrdersSummary {
            orders: 9,
            familiars: 10,
            roles: 19,
            members: vec![],
        });
        let check = orders_check(&valid);
        assert_eq!(check.status, "pass");
        assert_eq!(check.message, "9 orders, 10 familiars, 19 roles valid");

        let mut invalid = make_doctor_report();
        invalid.orders = familiar_orders::OrdersStatus::Invalid(vec![
            "order supreme holds 2 familiar(s) [\"cody\", \"nova\"], allowed 1..1".into(),
            "could not read /tmp/coven-home/familiars.toml".into(),
        ]);
        let check = orders_check(&invalid);
        assert_eq!(check.status, "fail");
        assert_eq!(
            check.message,
            "2 problem(s): order supreme holds 2 familiar(s) [\"cody\", \"nova\"], allowed 1..1; \
             could not read <familiars-manifest>"
        );
        assert_eq!(check.hint.as_deref(), Some(ORDERS_INVALID_HINT));
        assert!(!invalid.healthy());
    }

    #[test]
    fn doctor_bad_repo_hint_redacts_the_entrys_actual_config_source() {
        let mut report = make_doctor_report();
        report.repos.push(DoctorRepoReport {
            name: "openclaw".to_string(),
            path: PathBuf::from("/does/not/exist"),
            config_path: PathBuf::from("/tmp/settings.json"),
            ok: false,
        });

        let check = doctor_checks(&report)
            .into_iter()
            .find(|check| check.id == "repo:openclaw")
            .expect("repo check");
        assert_eq!(check.status, "fail");
        assert_eq!(
            check.hint.as_deref(),
            Some("fix the path in <repos-config>")
        );
    }

    #[test]
    fn doctor_repo_config_path_tracks_settings_overrides() {
        let legacy = Path::new("/tmp/repos.toml");
        let settings_path = Path::new("/tmp/settings.json");
        let mut loaded = settings::Settings::default();
        loaded.coven_cli.repos.insert(
            "settings-repo".to_string(),
            settings::RepoSettings {
                path: PathBuf::from("/tmp/repo"),
            },
        );

        assert_eq!(
            doctor_repo_config_path("settings-repo", legacy, Some(settings_path), Some(&loaded)),
            settings_path
        );
        assert_eq!(
            doctor_repo_config_path("legacy-repo", legacy, Some(settings_path), Some(&loaded)),
            legacy
        );
    }

    #[test]
    fn doctor_json_body_shapes_the_scriptable_envelope() {
        let mut report = make_doctor_report();
        report.harnesses = vec![make_harness_with_hint("codex", false, "npm i -g codex\n")];
        report.engine = None;
        report.engine_auth = None;
        report.default_harness = None;

        let body = doctor_json_body(&report);
        assert_eq!(body["ok"], serde_json::json!(false));
        assert_eq!(body["blocking"], serde_json::json!(true));
        assert_eq!(body["store"], serde_json::json!("<coven-home>"));
        assert_eq!(body["project"], serde_json::json!("<project>"));
        let checks = body["checks"].as_array().expect("checks array");
        let harness_check = checks
            .iter()
            .find(|check| check["id"] == "harness:codex")
            .expect("harness:codex check");
        assert_eq!(harness_check["status"], "warn");
        assert_eq!(harness_check["hint"], "npm i -g codex");
        let aggregate = checks
            .iter()
            .find(|check| check["id"] == "harnesses")
            .expect("harnesses check");
        assert_eq!(aggregate["status"], "fail");
        let engine = checks
            .iter()
            .find(|check| check["id"] == "engine")
            .expect("engine check");
        assert_eq!(engine["status"], "fail");
        assert_eq!(engine["hint"], "run: coven engine install");
        let familiars = checks
            .iter()
            .find(|check| check["id"] == "familiars")
            .expect("familiars check");
        assert_eq!(
            familiars["message"],
            "none configured (<familiars-manifest>)"
        );
        assert!(
            !body.to_string().contains("/tmp/"),
            "doctor JSON must not expose host-specific fixture paths: {body}"
        );
        assert!(
            checks
                .iter()
                .all(|check| check["id"] != "credentials:engine"),
            "engine-missing reports must omit the engine credentials row"
        );
        let steps = body["nextSteps"].as_array().expect("nextSteps array");
        assert!(
            steps
                .iter()
                .any(|step| step.as_str().unwrap_or_default().contains("coven doctor")),
            "setup loop should tell the user to rerun doctor: {steps:?}"
        );
    }

    #[test]
    fn doctor_passing_report_keeps_authentication_checks_non_blocking_and_unverified() {
        let body = doctor_json_body(&make_doctor_report());
        assert_eq!(body["ok"], serde_json::json!(true));
        assert_eq!(body["blocking"], serde_json::json!(false));
        let checks = body["checks"].as_array().expect("checks array");
        let daemon = checks
            .iter()
            .find(|check| check["id"] == "daemon")
            .expect("daemon check");
        assert_eq!(daemon["status"], "pass");
        assert!(
            daemon["message"]
                .as_str()
                .unwrap_or_default()
                .contains("pid 42, socket <daemon-socket>"),
            "daemon message should carry the pid: {daemon}"
        );
        let engine = checks
            .iter()
            .find(|check| check["id"] == "engine")
            .expect("engine check");
        assert!(
            engine["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("<engine>")),
            "engine path should be role-redacted: {engine}"
        );
        let credentials = checks
            .iter()
            .find(|check| check["id"] == "credentials:engine")
            .expect("credentials:engine check");
        assert_eq!(credentials["status"], "warn");
        assert_eq!(
            credentials["message"],
            "authentication configured; provider turn not verified"
        );
        let codex_credentials = checks
            .iter()
            .find(|check| check["id"] == "credentials:codex")
            .expect("credentials:codex check");
        assert_eq!(codex_credentials["status"], "warn");
        assert_eq!(
            codex_credentials["message"],
            "executable available; authentication not verified"
        );
        assert!(
            checks.iter().all(|check| check["status"] != "fail"),
            "healthy report must not contain fail checks"
        );
    }

    #[test]
    fn credentials_lines_skips_coven_code_harness() {
        let harnesses = vec![make_harness(engine::ENGINE_HARNESS_ID, true)];
        // coven-code harness should be skipped — only the engine row appears
        let lines = credentials_lines(Some(Some(true)), &harnesses);
        assert_eq!(lines.len(), 1, "coven-code harness must not produce a row");
    }

    #[test]
    fn credentials_lines_available_harness_separates_setup_from_turn_verification() {
        let harnesses = vec![
            make_harness_with_hint("codex", true, "npm install -g @openai/codex"),
            make_harness_with_hint("claude", true, "npm install -g @anthropic-ai/claude-code"),
        ];
        let lines = credentials_lines(Some(Some(true)), &harnesses);
        // engine row + 2 harness rows
        assert_eq!(lines.len(), 3);
        let codex_line = &lines[1];
        assert!(codex_line.contains("[--]"), "got: {codex_line}");
        assert!(
            codex_line.contains("authentication not verified"),
            "got: {codex_line}"
        );
        assert!(
            codex_line.contains("coven setup codex"),
            "got: {codex_line}"
        );
        assert!(
            codex_line.contains("explicitly authorized test turn"),
            "got: {codex_line}"
        );
        let claude_line = &lines[2];
        assert!(claude_line.contains("[--]"), "got: {claude_line}");
        assert!(
            claude_line.contains("authentication not verified"),
            "got: {claude_line}"
        );
        assert!(
            claude_line.contains("coven setup claude"),
            "got: {claude_line}"
        );
        assert!(
            claude_line.contains("explicitly authorized test turn"),
            "got: {claude_line}"
        );
    }

    #[test]
    fn credentials_lines_unavailable_harness_shows_not_installed() {
        let harnesses = vec![make_harness_with_hint(
            "codex",
            false,
            "npm install -g @openai/codex",
        )];
        let lines = credentials_lines(Some(Some(true)), &harnesses);
        assert_eq!(lines.len(), 2);
        let codex_line = &lines[1];
        assert!(codex_line.contains("[--]"), "got: {codex_line}");
        assert!(codex_line.contains("not installed"), "got: {codex_line}");
    }

    #[test]
    fn version_line_with_installed_engine() {
        let line = version_line("0.7.0-3-gabc123", Some("0.6.1"), "0.6.1");
        assert_eq!(
            line,
            "coven 0.7.0-3-gabc123 (engine coven-code 0.6.1, pinned 0.6.1)"
        );
    }

    #[test]
    fn version_line_engine_not_installed() {
        let line = version_line("0.7.0-3-gabc123", None, "0.6.1");
        assert_eq!(
            line,
            "coven 0.7.0-3-gabc123 (engine not installed, pinned 0.6.1)"
        );
    }
    #[test]
    fn mobile_restore_install_accepts_every_base64url_prefix() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

        for prefix in 0_u8..64 {
            let mut bytes = [0_u8; 32];
            bytes[0] = prefix << 2;
            let pin = URL_SAFE_NO_PAD.encode(bytes);
            for equals in [false, true] {
                let mut args: Vec<String> = [
                    "coven",
                    "memory",
                    "mobile",
                    "restore",
                    "install",
                    "--authority",
                    "authority.json",
                    "--snapshot-home",
                    "snapshot",
                    "--operation-id",
                    "00000000-0000-0000-0000-000000000001",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect();
                if equals {
                    args.push(format!("--installation-fingerprint={pin}"));
                } else {
                    args.extend(["--installation-fingerprint".to_owned(), pin.clone()]);
                }
                let parsed = Cli::try_parse_from(args).unwrap_or_else(|error| {
                    panic!("valid base64url prefix {prefix}, equals={equals}: {error}")
                });
                match parsed.command {
                    Some(Command::Memory {
                        command:
                            Some(MemoryCommand::Mobile {
                                command:
                                    MobileMemoryCommand::Restore {
                                        command:
                                            MobileRestoreCommand::Install {
                                                installation_fingerprint,
                                                ..
                                            },
                                    },
                            }),
                        ..
                    }) => assert_eq!(installation_fingerprint, pin),
                    other => panic!("expected mobile restore install, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn mobile_restore_install_rejects_unknown_options_and_missing_values() {
        let args = [
            "coven",
            "memory",
            "mobile",
            "restore",
            "install",
            "--authority",
            "authority.json",
            "--snapshot-home",
            "snapshot",
            "--operation-id",
            "00000000-0000-0000-0000-000000000001",
        ];
        let mut unknown = args.to_vec();
        unknown.extend([
            "--installation-fingerprint",
            "-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "--unrecognized-option",
        ]);
        assert!(Cli::try_parse_from(unknown).is_err());
        let mut missing = args.to_vec();
        missing.push("--installation-fingerprint");
        assert!(Cli::try_parse_from(missing).is_err());
    }

    #[test]
    fn mobile_restore_export_cli_requires_explicit_private_output() {
        for json in [false, true] {
            let mut args = vec![
                "coven",
                "memory",
                "mobile",
                "restore",
                "export",
                "--output",
                "/private/backups/authority.json",
            ];
            if json {
                args.push("--json");
            }
            assert!(
                Cli::try_parse_from(args).is_ok(),
                "mobile restore export route missing"
            );
        }
        assert!(Cli::try_parse_from(["coven", "memory", "mobile", "restore", "export"]).is_err());
    }
}
