use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use coven_runtime_spec::{Capabilities, ModelIdTransform, SandboxMapping, StreamArgs};
use serde::{Deserialize, Serialize};

pub const EXTERNAL_ADAPTER_MANIFEST_ENV: &str = "COVEN_HARNESS_ADAPTER_MANIFEST";
pub const EXTERNAL_ADAPTER_DIRS_ENV: &str = "COVEN_HARNESS_ADAPTER_DIRS";
pub const CLAUDE_BYPASS_PERMISSIONS_ENV: &str = "COVEN_CLAUDE_BYPASS_PERMISSIONS";
pub const TRUSTED_ADAPTERS_DIR_NAME: &str = "adapters";
#[doc(hidden)]
pub const SHADOWED_BUILTIN_MANIFEST_SUFFIX: &str = ".shadowed-by-builtin";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HarnessSummary {
    pub id: String,
    pub label: String,
    pub executable: String,
    pub available: bool,
    pub install_hint: String,
    pub capabilities: Capabilities,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_budget: Option<crate::run_budget::Adapter>,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct ChatHarnessSummary {
    pub summary: HarnessSummary,
    pub supports_chat_resume: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessLaunchMode {
    Interactive,
    NonInteractive,
    /// Long-lived stream-json process: stdin reads newline-delimited JSON
    /// messages, stdout writes newline-delimited JSON events. Only
    /// `claude` supports this today (`-p --input-format stream-json
    /// --output-format stream-json --verbose`).
    ///
    /// Capability is enforced at two layers:
    /// - `command_parts_for_harness_with_conversation` (the offline arg
    ///   builder): codex's `stream_args` returns `None`, so the builder
    ///   falls back to non-interactive args. This makes the function
    ///   safe to call standalone.
    /// - `daemon::LiveSessionRuntime::launch_session` (the live runtime):
    ///   explicitly rejects stream-mode launches when
    ///   `harness_supports_stream_mode(harness)` is false, returning a
    ///   structured `500 launch_failed` so the client sees the actual
    ///   constraint instead of a silently-downgraded behavior. The
    ///   chat layer is the only caller that requests Stream today and
    ///   already gates on `harness_supports_stream_mode` before doing so.
    Stream,
}

/// Exact, daemon-authorized launch policy for unattended Codex work.
///
/// This is deliberately not a general-purpose permission enum. The local API
/// accepts only this one policy today, and the harness builder independently
/// enforces its Codex/non-interactive boundary so another caller cannot use it
/// to broaden an interactive or unsupported launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchPolicy {
    UnattendedWorkspaceWrite {
        add_dirs: Vec<String>,
    },
    ClaudeScopedWrite(crate::claude_write_scope::ClaudeWriteScope),
    /// A permission the daemon enforces for a dispatched familiar (#2095).
    ///
    /// Unlike the interactive `permission` option, which is a warned no-op
    /// for a harness that declares no sandbox mapping, this policy fails the
    /// launch when the harness cannot apply the mode. It also keeps the
    /// `COVEN_CLAUDE_BYPASS_PERMISSIONS` opt-in from adding a second,
    /// contradictory `--permission-mode`.
    EnforcedPermission(Permission),
    /// A main-session scope whose permission was fixed as read-only on its
    /// first turn. Stricter than `EnforcedPermission(ReadOnly)`, which
    /// dispatches use and which keeps the shell: this one offers Claude Code
    /// only [`READ_ONLY_SCOPE_TOOLS`], no MCP servers, and its own settings
    /// file. Bundled Claude streams only.
    ReadOnlyScope,
    /// Fresh Antigravity stream. The daemon closes stdin after the approved prompt.
    AntigravityEditTurn,
}

/// The only tools a [`LaunchPolicy::ReadOnlyScope`] launch offers.
pub const READ_ONLY_SCOPE_TOOLS: &str = "Read,Glob,Grep";

impl LaunchPolicy {
    pub fn unattended_workspace_write(add_dirs: Vec<String>) -> Self {
        Self::UnattendedWorkspaceWrite { add_dirs }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessSpeed {
    Fast,
    Balanced,
    Thorough,
}

impl HarnessSpeed {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "fast" => Ok(Self::Fast),
            "balanced" => Ok(Self::Balanced),
            "thorough" => Ok(Self::Thorough),
            other => {
                anyhow::bail!("invalid speed `{other}`; expected one of: fast, balanced, thorough")
            }
        }
    }

    #[doc(hidden)]
    pub fn claude_effort(self) -> &'static str {
        match self {
            Self::Fast => "low",
            Self::Balanced => "medium",
            Self::Thorough => "high",
        }
    }
}

/// Sandbox/permission policy requested for a harness run. Maps to each
/// harness's native sandbox flag (codex `--sandbox`, claude `--permission-mode`)
/// so the composer's Access chip is actually enforced rather than advisory.
/// `Full` preserves today's behavior (no restriction); `ReadOnly` locks the
/// harness out of writes/network per its native read-only mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Full,
    ReadOnly,
}

impl Permission {
    /// Parse a CLI value. Accepts `"full"` / `"read-only"` (trimmed,
    /// case-insensitive); bails on anything else.
    pub fn parse(s: &str) -> Result<Permission> {
        match s.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(Permission::Full),
            "read-only" => Ok(Permission::ReadOnly),
            other => {
                anyhow::bail!("invalid permission `{other}`; expected one of: full, read-only")
            }
        }
    }

    /// Canonical string form, echoed back in the stream-json `system.init`
    /// `permission` field so clients (Cave) can confirm acceptance.
    pub fn as_str(self) -> &'static str {
        match self {
            Permission::Full => "full",
            Permission::ReadOnly => "read-only",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HarnessLaunchOptions<'a> {
    pub model: Option<&'a str>,
    pub think: bool,
    pub speed: Option<HarnessSpeed>,
    /// Claude Code's fast mode: the same model, served quicker at a higher
    /// price. Separate from `speed`, which sets how hard the model thinks.
    pub fast_mode: bool,
    /// Explicit finite model-round allowance, never a prompt-text hint.
    pub max_turns: Option<u32>,
    /// Sandbox/permission policy. `None` leaves the harness at its default
    /// (equivalent to `Full`); `Some(_)` forwards the harness's native
    /// sandbox flag when the spec declares one. `Option<Permission>` stays
    /// `Copy` because `Permission` is `Copy`.
    pub permission: Option<Permission>,
    /// Additional directories the harness should trust beyond its cwd
    /// (`coven run --add-dir <DIR>`, repeatable). Each entry forwards as
    /// `[add_dir_flag, <dir>]` when the spec declares an add-dir mechanism;
    /// harnesses that declare none make the flag a warned no-op. Blank
    /// entries are skipped. A shared slice keeps the struct `Copy`.
    pub add_dirs: &'a [String],
    /// Explicit daemon-authorized unattended policy. This is separate from
    /// the interactive composer's `permission` option: it always maps to
    /// Codex approval-never plus workspace-write, and is rejected for every
    /// other harness or launch mode.
    pub launch_policy: Option<&'a LaunchPolicy>,
}

impl<'a> HarnessLaunchOptions<'a> {
    #[doc(hidden)]
    pub fn normalized_model(self) -> Option<&'a str> {
        self.model.map(str::trim).filter(|m| !m.is_empty())
    }

    /// The permission this launch runs under: the enforced policy when there
    /// is one, otherwise the requested option.
    #[doc(hidden)]
    pub fn effective_permission(self) -> Option<Permission> {
        match self.launch_policy {
            Some(LaunchPolicy::EnforcedPermission(permission)) => Some(*permission),
            Some(LaunchPolicy::ReadOnlyScope) => Some(Permission::ReadOnly),
            _ => self.permission,
        }
    }

    #[doc(hidden)]
    pub fn claude_effort(self) -> Option<&'static str> {
        self.speed
            .map(HarnessSpeed::claude_effort)
            .or_else(|| self.think.then_some("high"))
    }
}

/// Declared capabilities for a configured harness id, consulting built-ins
/// and external adapter manifests alike — a manifest that declares
/// `capabilities.stream` passes the same gates claude does. Unknown ids get
/// the conservative baseline (all off). Falls back to built-ins only if the
/// external manifests fail to load (the launch path will surface that error
/// with full context).
#[doc(hidden)]
pub fn declared_capabilities(harness_id: &str) -> Capabilities {
    declared_capabilities_in(
        &configured_harness_specs().unwrap_or_else(|_| built_in_harness_specs()),
        harness_id,
    )
}

#[doc(hidden)]
pub fn declared_capabilities_in(specs: &[HarnessCommandSpec], harness_id: &str) -> Capabilities {
    specs
        .iter()
        .find(|spec| spec.id == harness_id)
        .map(|spec| spec.capabilities)
        .unwrap_or(Capabilities::BASELINE)
}

/// The stream-mode wire format the configured harness declares. Unknown ids
/// get the Claude-shaped default, which is a pass-through.
pub fn declared_stream_protocol(harness_id: &str) -> StreamProtocol {
    declared_stream_protocol_in(
        &configured_harness_specs().unwrap_or_else(|_| built_in_harness_specs()),
        harness_id,
    )
}

#[doc(hidden)]
pub fn declared_stream_protocol_in(
    specs: &[HarnessCommandSpec],
    harness_id: &str,
) -> StreamProtocol {
    specs
        .iter()
        .find(|spec| spec.id == harness_id)
        .map(|spec| spec.stream_protocol)
        .unwrap_or_default()
}

/// The argv tail that carries a one-shot prompt on a stream-mode launch: the
/// declared prompt flag bound with `=` for a harness that rejects a positional
/// prompt, and the `-- <prompt>` options-terminator form otherwise.
pub fn stream_prompt_args(harness_id: &str, prompt: &str) -> Vec<String> {
    stream_prompt_args_in(
        &configured_harness_specs().unwrap_or_else(|_| built_in_harness_specs()),
        harness_id,
        prompt,
    )
}

#[doc(hidden)]
pub fn stream_prompt_args_in(
    specs: &[HarnessCommandSpec],
    harness_id: &str,
    prompt: &str,
) -> Vec<String> {
    match specs
        .iter()
        .find(|spec| spec.id == harness_id)
        .and_then(|spec| spec.prompt_flag.as_deref())
    {
        Some(flag) => vec![format!("{flag}={prompt}")],
        None => vec!["--".to_string(), prompt.to_string()],
    }
}

/// The program and arguments that list the harness's available models, when
/// the adapter declares a model listing.
pub fn models_command(harness_id: &str) -> Result<Option<(String, Vec<String>)>> {
    Ok(models_command_in(&configured_harness_specs()?, harness_id)
        .map(|(executable, args)| (spawn_executable_for_platform(&executable), args)))
}

#[doc(hidden)]
pub fn models_command_in(
    specs: &[HarnessCommandSpec],
    harness_id: &str,
) -> Option<(String, Vec<String>)> {
    let spec = specs.iter().find(|spec| spec.id == harness_id)?;
    let args = spec.models_command.clone()?;
    Some((spec.executable.clone(), args))
}

/// Whether the harness CLI has a long-lived JSON-streaming mode the daemon
/// can keep alive across chat turns. Claude does (`stream-json`); codex
/// doesn't (only one-shot `codex exec`). Unix kills the stream process tree
/// with process groups; Windows uses a Job Object owned by the daemon.
pub fn harness_supports_stream_mode(harness_id: &str) -> bool {
    declared_capabilities(harness_id).stream
}

/// Hint passed when a chat turn wants to participate in a multi-turn
/// conversation by reusing the underlying harness CLI's session-resume
/// mechanism. Consulted in `NonInteractive` mode (each turn cold-starts
/// claude/codex with `--resume`/`exec resume`) and in `Stream` mode (the
/// long-lived claude process is launched with `--session-id`/`--resume`
/// up front).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationHint {
    /// First turn of a conversation. The harness should create a session
    /// claimed under this id so later turns can resume it.
    Init { id: String },
    /// Subsequent turn. The harness should resume the session at this id and
    /// append the new prompt to its history.
    Resume { id: String },
}

impl ConversationHint {
    pub fn id(&self) -> &str {
        match self {
            ConversationHint::Init { id } | ConversationHint::Resume { id } => id,
        }
    }
}

/// Whether the harness CLI lets the caller pre-assign a session id at launch
/// time (e.g. `claude --session-id <uuid>`). Harnesses that auto-generate
/// session ids (e.g. codex) return `false`; the chat app captures the id from
/// the first turn's output instead. See `docs/chat-persistence.md`.
pub fn harness_supports_preassigned_session_id(harness_id: &str) -> bool {
    declared_capabilities(harness_id).preassigned_session_id
}

/// Whether a chat turn launched against this harness can reuse the prior
/// turn's conversation via the harness CLI's session-resume mechanism. See
/// `docs/chat-persistence.md` for the per-harness mechanics.
///
/// Data-driven off the configured spec's declared `continuity_args`
/// (built-ins and installed adapter manifests alike): resume needs a
/// declared resume launch shape plus a way to learn the session id — either
/// pre-assignment via `session_id_flag` (claude, copilot, grok) or codex's
/// chat-side capture of the `session id:` banner from first-turn output.
///
/// The engine (`coven-code`) is carved out even though it declares
/// continuity args: those serve resume-by-*engine-assigned* id (`coven run`
/// flows), but per ENGINE-CONTRACT.md its `--session-id` is a tracking tag,
/// not a persistence key — sessions never become loadable under a
/// pre-assigned id, so chat's pick-the-id-up-front flow cannot resume it.
/// Verified empirically against engine 0.7.0.
#[doc(hidden)]
pub fn spec_supports_chat_resume(spec: &HarnessCommandSpec) -> bool {
    if spec.id == crate::engine::ENGINE_HARNESS_ID {
        return false;
    }

    spec.continuity_args.as_ref().is_some_and(|continuity| {
        continuity.has_resume_launch()
            && (continuity.session_id_flag().is_some() || spec.id == "codex")
    })
}

pub fn harness_supports_think(harness_id: &str) -> bool {
    declared_capabilities(harness_id).think
}

pub fn harness_supports_speed(harness_id: &str) -> bool {
    declared_capabilities(harness_id).speed
}

/// Fast mode is a Claude Code setting, carried by the settings Coven gives a
/// headless launch. No adapter manifest can declare it.
pub(crate) fn harness_supports_fast_mode(harness_id: &str) -> bool {
    harness_id == "claude"
}

// The sandbox/permission mapping is the shared `coven_runtime_spec::SandboxMapping`:
// either a single `--flag value` pair per policy (codex, claude) or a whole
// argv list per policy for harnesses whose permission surface is
// boolean/multi-token flags (e.g. GitHub Copilot CLI's `--allow-all` /
// `--deny-tool …`).
impl Permission {
    /// The shared-spec equivalent, for driving `SandboxMapping::args`.
    #[doc(hidden)]
    pub fn to_spec(self) -> coven_runtime_spec::Permission {
        match self {
            Permission::Full => coven_runtime_spec::Permission::Full,
            Permission::ReadOnly => coven_runtime_spec::Permission::ReadOnly,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessCommandSpec {
    pub id: String,
    pub label: String,
    pub executable: String,
    pub interactive_prompt_prefix_args: Vec<String>,
    pub non_interactive_prompt_prefix_args: Vec<String>,
    pub install_hint: String,
    pub source: String,
    pub manifest_path: Option<String>,
    /// CLI flag name to pass a system-prompt string (e.g. `Some("--system-prompt")`
    /// for Claude). `None` means the harness has no such flag and identity
    /// should be injected by prepending a preamble to the prompt instead.
    pub system_prompt_flag: Option<String>,
    /// CLI flag name that carries the user prompt as its VALUE rather than a
    /// trailing positional (e.g. `Some("--prompt")` for Copilot, which
    /// rejects positional prompts outright). When set, `prompt_args` appends
    /// `--flag=<prompt>` instead of the `-- <prompt>` options-terminator form.
    /// `None` (the default) keeps the positional-append behavior.
    pub prompt_flag: Option<String>,
    /// Interactive-mode override for `prompt_flag`, for harnesses whose
    /// interactive entrypoint takes the prompt behind a *different* flag than
    /// the non-interactive one (e.g. Copilot's `--interactive <prompt>` opens
    /// the TUI and runs the prompt, while `--prompt <prompt>` exits after
    /// completion). Only consulted in `HarnessLaunchMode::Interactive`, where
    /// it falls back to `prompt_flag` when unset.
    pub interactive_prompt_flag: Option<String>,
    /// CLI flag name to select a model (e.g. `Some("--model")` for both Codex and
    /// Claude). When set, `coven run --model <ID>` forwards `[flag, <model>]`.
    /// `None` (and no `model_arg_template`) means the harness declares no model
    /// mechanism, so `--model` is a no-op for it (warn, don't error).
    pub model_flag: Option<String>,
    /// Optional argv template for harnesses whose model selection isn't a simple
    /// `--flag <value>` pair (e.g. Codex's `-c model=<value>`). The template is
    /// split on whitespace into argv tokens and the `{model}` placeholder is
    /// substituted in each token (no shell quoting). Takes precedence over
    /// `model_flag` when both are set.
    pub model_arg_template: Option<String>,
    /// How a provider-qualified model id is forwarded to this harness.
    pub model_id_transform: ModelIdTransform,
    /// How this harness enforces a sandbox/permission policy. `Some(_)` maps
    /// `coven run --permission <full|read-only>` to `[flag, value]`; `None`
    /// means the harness declares no sandbox mechanism, so `--permission` is a
    /// warned no-op for it (mirrors `model_flag`).
    pub sandbox: Option<SandboxMapping>,
    /// CLI flag name that grants the harness access to an additional directory
    /// beyond its cwd (e.g. `Some("--add-dir")` for Codex, Claude, and the
    /// engine). When set, each `coven run --add-dir <DIR>` repeats as
    /// `[flag, <dir>]` ahead of the prompt so granted project roots are real
    /// grants, not advisory prompt text. `None` means the harness declares no
    /// such mechanism, so `--add-dir` is a warned no-op for it (mirrors
    /// `model_flag`).
    pub add_dir_flag: Option<String>,
    /// Behavioral capabilities (stream mode, session pre-assignment, think,
    /// speed). Shared type with the coven-runtimes manifest spec so built-in
    /// harnesses and external adapters declare what they can do through the
    /// same struct instead of hardcoded harness-id checks.
    pub capabilities: Capabilities,
    /// Stream-json launch args (prefix argv plus session pre-assign/resume
    /// flags). Required when `capabilities.stream`; shared type with the
    /// coven-runtimes manifest spec.
    pub stream_args: Option<StreamArgs>,
    /// One-shot non-interactive session-continuity args. This mirrors
    /// `stream_args` for cold-started turns: adapters declare how to initialize
    /// or resume an upstream conversation without Coven hardcoding ids.
    pub continuity_args: Option<ContinuityArgs>,
    /// The wire format this harness speaks in stream mode. Everything that
    /// reads a stream session reads Claude-shaped frames; a harness with its
    /// own protocol is translated at the process boundary.
    pub stream_protocol: StreamProtocol,
    /// CLI flag that takes a reasoning-effort level (`low`, `medium`, `high`).
    /// When set, `coven run --think` and `--speed` forward `[flag, <level>]`.
    /// `None` means the harness declares no effort mechanism, so both are
    /// warned no-ops for it.
    pub effort_flag: Option<String>,
    /// Arguments that make the harness print the models the signed-in account
    /// can use, one `<id>  <label>` per line (e.g. `["models"]`). `None` means
    /// the harness declares no model listing.
    pub models_command: Option<Vec<String>>,
}

/// The wire format a stream-mode harness speaks on stdin and stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub enum StreamProtocol {
    /// Claude Code's `stream-json`: `type`-keyed frames out, `type: "user"`
    /// envelopes in. The default, and the shape every consumer reads.
    #[default]
    #[serde(rename = "claude-stream-json")]
    ClaudeStreamJson,
    /// The Antigravity CLI's `stream-json`: `event`-keyed frames out,
    /// `event: "user"` envelopes in. Translated by `crate::agy_stream`.
    #[serde(rename = "agy-stream-json")]
    AgyStreamJson,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuityArgs {
    #[serde(default, alias = "initPrefixArgs")]
    pub init_prefix_args: Vec<String>,
    #[serde(default, alias = "resumePrefixArgs")]
    pub resume_prefix_args: Vec<String>,
    #[serde(
        default,
        alias = "sessionIdFlag",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_id_flag: Option<String>,
    #[serde(default, alias = "resumeFlag", skip_serializing_if = "Option::is_none")]
    pub resume_flag: Option<String>,
}

impl ContinuityArgs {
    #[doc(hidden)]
    pub fn session_id_flag(&self) -> Option<&str> {
        self.session_id_flag
            .as_deref()
            .map(str::trim)
            .filter(|flag| !flag.is_empty())
    }

    #[doc(hidden)]
    pub fn resume_flag(&self) -> Option<&str> {
        self.resume_flag
            .as_deref()
            .map(str::trim)
            .filter(|flag| !flag.is_empty())
    }

    #[doc(hidden)]
    pub fn has_init_launch(&self) -> bool {
        self.session_id_flag().is_some()
            || self
                .init_prefix_args
                .iter()
                .any(|arg| !arg.trim().is_empty())
    }

    #[doc(hidden)]
    pub fn has_resume_launch(&self) -> bool {
        self.resume_flag().is_some()
            || self
                .resume_prefix_args
                .iter()
                .any(|arg| !arg.trim().is_empty())
    }
}

impl HarnessCommandSpec {
    /// The built-in engine adapter declares the additive contract; actual
    /// executable support is negotiated independently before launch.
    pub fn run_budget(&self) -> Option<crate::run_budget::Adapter> {
        (self.id == crate::engine::ENGINE_HARNESS_ID && self.source == "bundled").then_some(
            crate::run_budget::Adapter {
                version: 1,
                flag: "--max-turns",
            },
        )
    }

    /// Whether this harness declares any way to take a model selection.
    /// Adapters that declare none make `coven run --model` a warned no-op.
    pub fn supports_model(&self) -> bool {
        self.model_flag.is_some() || self.model_arg_template.is_some()
    }

    /// Translate a requested model id into argv tokens for this harness,
    /// applying its declared provider-prefix transform first. Returns an empty
    /// vec when the harness declares no model mechanism (caller decides whether
    /// to warn).
    pub fn model_args(&self, model: &str) -> Result<Vec<String>> {
        let transformed = match self.model_id_transform {
            ModelIdTransform::StripProvider => normalize_model_id(model),
            ModelIdTransform::Preserve => model,
        };
        if self.supports_model() && !is_safe_model_arg(transformed) {
            return Err(anyhow!(
                "model id is unsafe after adapter transform for harness `{}`: {transformed:?}",
                self.id,
            ));
        }
        if let Some(template) = self.model_arg_template.as_deref() {
            return Ok(expand_model_template(template, transformed));
        }
        if let Some(flag) = self.model_flag.as_deref() {
            return Ok(vec![flag.to_string(), transformed.to_string()]);
        }
        Ok(Vec::new())
    }

    /// Whether this harness declares any way to enforce a sandbox/permission
    /// policy. Adapters that declare none make `coven run --permission` a
    /// warned no-op.
    pub fn supports_permission(&self) -> bool {
        self.sandbox.is_some()
    }

    /// Translate a requested permission policy into argv tokens for this
    /// harness. Returns an empty vec when the harness declares no sandbox
    /// mechanism (caller decides whether to warn).
    pub fn sandbox_args(&self, permission: Permission) -> Vec<String> {
        match &self.sandbox {
            Some(mapping) => mapping.args(permission.to_spec()),
            None => Vec::new(),
        }
    }

    /// Whether this harness declares a native way to trust additional
    /// directories. Adapters that declare none make `coven run --add-dir` a
    /// warned no-op.
    pub fn supports_add_dir(&self) -> bool {
        self.add_dir_flag.is_some()
    }

    /// Translate requested additional directories into argv tokens for this
    /// harness: one `[flag, <dir>]` pair per non-blank entry. Returns an empty
    /// vec when the harness declares no add-dir mechanism (caller decides
    /// whether to warn).
    pub fn add_dir_args(&self, dirs: &[String]) -> Vec<String> {
        let Some(flag) = self.add_dir_flag.as_deref() else {
            return Vec::new();
        };
        dirs.iter()
            .map(|dir| dir.trim())
            .filter(|dir| !dir.is_empty())
            .flat_map(|dir| [flag.to_string(), dir.to_string()])
            .collect()
    }
}

/// Strip a leading `provider/` namespace from a model id for adapters that
/// declare [`ModelIdTransform::StripProvider`]. A bare id with no slash passes
/// through unchanged.
pub fn normalize_model_id(model: &str) -> &str {
    match model.split_once('/') {
        Some((provider, rest))
            if !provider.is_empty() && !rest.is_empty() && !rest.starts_with('/') =>
        {
            rest
        }
        _ => model,
    }
}

/// Model values are passed as process argv, but some runtimes parse a
/// flag-shaped value as another option even when it follows `--model`.
/// Validate after the adapter transform so `provider/--flag` cannot bypass
/// this boundary by becoming `--flag` only after prefix stripping.
#[doc(hidden)]
pub fn is_safe_model_arg(model: &str) -> bool {
    let mut chars = model.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphanumeric())
        && !model.contains("..")
        && chars.all(|ch| {
            ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '/' | '@' | '+' | '-')
        })
}

/// Expand a `model_arg_template` into argv tokens: split on whitespace, then
/// substitute every `{model}` placeholder with `model` in each token. No shell
/// quote interpretation — each whitespace-separated token becomes one argv entry.
#[doc(hidden)]
pub fn expand_model_template(template: &str, model: &str) -> Vec<String> {
    template
        .split_whitespace()
        .map(|token| token.replace("{model}", model))
        .collect()
}

impl HarnessCommandSpec {
    pub fn prompt_args(&self, prompt: &str, mode: HarnessLaunchMode) -> Vec<String> {
        let prefix_args = match mode {
            HarnessLaunchMode::Interactive => &self.interactive_prompt_prefix_args,
            HarnessLaunchMode::NonInteractive => &self.non_interactive_prompt_prefix_args,
            // Stream mode bypasses `prompt_args` entirely (no trailing
            // prompt; messages arrive on stdin). Fall back to
            // non-interactive args if a caller somehow lands here.
            HarnessLaunchMode::Stream => &self.non_interactive_prompt_prefix_args,
        };

        // Some harnesses take the prompt as the VALUE of a flag rather than a
        // trailing positional (e.g. Copilot rejects positional prompts
        // outright). For those, append `--flag=<prompt>`. The `=` form keeps
        // a prompt that starts with `-` from being misparsed as a new
        // option, so it stays safe without an options terminator (which
        // would otherwise starve the flag of its value). Interactive mode
        // prefers the dedicated interactive flag when one is declared (e.g.
        // Copilot's `--interactive`), falling back to the shared prompt flag.
        let prompt_flag = match mode {
            HarnessLaunchMode::Interactive => self
                .interactive_prompt_flag
                .as_deref()
                .or(self.prompt_flag.as_deref()),
            _ => self.prompt_flag.as_deref(),
        };
        if let Some(flag) = prompt_flag {
            return prefix_args
                .iter()
                .cloned()
                .chain([format!("{flag}={prompt}")])
                .collect();
        }

        // The prompt is user data: a prompt starting with `-` must reach the
        // harness as the positional argument, not be parsed as flags, so it
        // always rides behind an options terminator.
        prefix_args
            .iter()
            .cloned()
            .chain(["--".to_string(), prompt.to_string()])
            .collect()
    }
}

pub fn built_in_harnesses() -> Vec<HarnessSummary> {
    built_in_harness_specs()
        .into_iter()
        .map(HarnessSummary::from_spec)
        .collect()
}

impl HarnessSummary {
    #[doc(hidden)]
    pub fn from_spec(spec: HarnessCommandSpec) -> Self {
        let run_budget = spec.run_budget();
        Self {
            run_budget,
            available: harness_available(&spec.executable),
            id: spec.id,
            label: spec.label,
            executable: spec.executable,
            install_hint: spec.install_hint,
            source: spec.source,
            manifest_path: spec.manifest_path,
            capabilities: spec.capabilities,
        }
    }
}

impl ChatHarnessSummary {
    #[doc(hidden)]
    pub fn from_spec(spec: HarnessCommandSpec) -> Self {
        let supports_chat_resume = spec_supports_chat_resume(&spec);
        Self {
            summary: HarnessSummary::from_spec(spec),
            supports_chat_resume,
        }
    }
}

/// Familiar identity context passed down from `coven run --familiar`.
/// Each harness spec decides how to surface this to the underlying CLI
/// (prompt prefix, `--system-prompt` flag, env var, etc.) so the
/// integration layer is harness-agnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamiliarContext {
    /// Canonical familiar id (e.g. `"charm"`).
    pub id: String,
    /// Human display name (e.g. `"Charm"`).
    pub display_name: String,
    /// Short role/theme description (e.g. `"Voice, Social, and Presence Familiar"`).
    pub role: Option<String>,
}

impl FamiliarContext {
    /// Render a concise identity preamble suitable for prepending to a prompt
    /// or injecting as a system-prompt block. Kept intentionally short so it
    /// doesn't crowd the actual task.
    pub fn identity_preamble(&self) -> String {
        match &self.role {
            Some(role) => format!(
                "[Identity: You are {name}, a {role}. Respond as {name}, not as the underlying tool.]",
                name = self.display_name,
                role = role,
            ),
            None => format!(
                "[Identity: You are {name}. Respond as {name}, not as the underlying tool.]",
                name = self.display_name,
            ),
        }
    }
}

pub fn built_in_harness_specs() -> Vec<HarnessCommandSpec> {
    vec![
        HarnessCommandSpec {
            id: "codex".to_string(),
            label: "Codex".to_string(),
            executable: crate::setup::codex::EXECUTABLE.to_string(),
            prompt_flag: None,
            interactive_prompt_flag: None,
            interactive_prompt_prefix_args: Vec::new(),
            non_interactive_prompt_prefix_args: crate::setup::codex::NON_INTERACTIVE_PREFIX_ARGS
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect(),
            install_hint: crate::setup::codex::INSTALL_GUIDANCE.to_string(),
            source: "bundled".to_string(),
            manifest_path: None,
            // Codex has no --system-prompt flag; identity is injected as a
            // bracketed preamble prepended to the prompt.
            system_prompt_flag: None,
            // `codex --model <MODEL>` selects the model. (`-c model="<MODEL>"`
            // is the equivalent override form, available via model_arg_template
            // for adapters that prefer it.)
            model_flag: Some("--model".to_string()),
            model_arg_template: None,
            model_id_transform: ModelIdTransform::StripProvider,
            // `codex exec --sandbox <mode>`: full → danger-full-access,
            // read-only → read-only. Verified against the installed codex CLI.
            sandbox: Some(SandboxMapping::Flag {
                flag: "--sandbox".to_string(),
                full: "danger-full-access".to_string(),
                read_only: "read-only".to_string(),
            }),
            // `codex exec --add-dir <DIR>` (repeatable): additional writable
            // directories alongside the workspace. Verified against the
            // installed codex CLI.
            add_dir_flag: Some("--add-dir".to_string()),
            // One-shot `codex exec` only: no stream-json mode, no session
            // pre-assignment (ids are captured from the first turn's output),
            // no think/speed toggles.
            capabilities: Capabilities::BASELINE,
            stream_args: None,
            stream_protocol: StreamProtocol::default(),
            effort_flag: None,
            models_command: None,
            continuity_args: Some(ContinuityArgs {
                init_prefix_args: Vec::new(),
                resume_prefix_args: vec![
                    "exec".to_string(),
                    "--skip-git-repo-check".to_string(),
                    "--color".to_string(),
                    "never".to_string(),
                    "resume".to_string(),
                ],
                session_id_flag: None,
                resume_flag: None,
            }),
        },
        HarnessCommandSpec {
            id: "claude".to_string(),
            label: "Claude Code".to_string(),
            executable: crate::setup::claude::EXECUTABLE.to_string(),
            prompt_flag: None,
            interactive_prompt_flag: None,
            interactive_prompt_prefix_args: Vec::new(),
            non_interactive_prompt_prefix_args: crate::setup::claude::NON_INTERACTIVE_PREFIX_ARGS
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect(),
            install_hint: crate::setup::claude::INSTALL_GUIDANCE.to_string(),
            source: "bundled".to_string(),
            manifest_path: None,
            system_prompt_flag: Some("--system-prompt".to_string()),
            // `claude --model <model>` accepts an alias or full model id.
            model_flag: Some("--model".to_string()),
            model_arg_template: None,
            model_id_transform: ModelIdTransform::StripProvider,
            // `claude --permission-mode <mode>`: full → bypassPermissions,
            // read-only → plan. Verified against the installed claude CLI.
            sandbox: Some(SandboxMapping::Flag {
                flag: "--permission-mode".to_string(),
                full: "bypassPermissions".to_string(),
                read_only: "plan".to_string(),
            }),
            // `claude --add-dir <directories...>` (repeatable): additional
            // directories tools may access. Verified against the installed
            // claude CLI.
            add_dir_flag: Some("--add-dir".to_string()),
            // Long-lived stream-json mode, `--session-id`/`--resume`
            // pre-assignment, and think/speed via `--effort`. These declared
            // values replace the former `harness_id == "claude"` checks.
            capabilities: Capabilities {
                stream: true,
                preassigned_session_id: true,
                think: true,
                speed: true,
            },
            // The stream-json launch recipe formerly hardcoded in
            // `stream_args()`; declared here so built-ins and manifest
            // adapters travel the same code path.
            stream_args: Some(StreamArgs {
                prefix_args: vec![
                    "--print".to_string(),
                    "--input-format".to_string(),
                    "stream-json".to_string(),
                    "--output-format".to_string(),
                    "stream-json".to_string(),
                    "--verbose".to_string(),
                ],
                session_id_flag: Some("--session-id".to_string()),
                resume_flag: Some("--resume".to_string()),
            }),
            stream_protocol: StreamProtocol::default(),
            effort_flag: Some("--effort".to_string()),
            models_command: None,
            continuity_args: Some(ContinuityArgs {
                init_prefix_args: vec!["--print".to_string()],
                resume_prefix_args: vec!["--print".to_string()],
                session_id_flag: Some("--session-id".to_string()),
                resume_flag: Some("--resume".to_string()),
            }),
        },
        HarnessCommandSpec {
            id: crate::engine::ENGINE_HARNESS_ID.to_string(),
            label: "Coven Code".to_string(),
            executable: crate::engine::ENGINE_HARNESS_ID.to_string(),
            prompt_flag: None,
            interactive_prompt_flag: None,
            interactive_prompt_prefix_args: Vec::new(),
            non_interactive_prompt_prefix_args: vec!["--print".to_string()],
            install_hint: "Install the Coven engine with `coven engine install`.".to_string(),
            source: "bundled".to_string(),
            manifest_path: None,
            // The engine composes its own base system prompt; append, never replace.
            system_prompt_flag: Some("--append-system-prompt".to_string()),
            model_flag: Some("--model".to_string()),
            model_arg_template: None,
            model_id_transform: ModelIdTransform::Preserve,
            // kebab-case values — the engine's --permission-mode differs from Claude
            // Code's camelCase bypassPermissions.
            sandbox: Some(SandboxMapping::Flag {
                flag: "--permission-mode".to_string(),
                full: "bypass-permissions".to_string(),
                read_only: "plan".to_string(),
            }),
            // `coven-code --add-dir <DIR>` (repeatable), mirroring Claude
            // Code's flag. Verified against the installed engine binary.
            add_dir_flag: Some("--add-dir".to_string()),
            capabilities: Capabilities {
                stream: true,
                preassigned_session_id: true,
                think: true,
                speed: true,
            },
            stream_args: Some(StreamArgs {
                prefix_args: vec![
                    "--print".to_string(),
                    "--input-format".to_string(),
                    "stream-json".to_string(),
                    "--output-format".to_string(),
                    "stream-json".to_string(),
                ],
                session_id_flag: Some("--session-id".to_string()),
                resume_flag: Some("--resume".to_string()),
            }),
            stream_protocol: StreamProtocol::default(),
            effort_flag: Some("--effort".to_string()),
            models_command: None,
            continuity_args: Some(ContinuityArgs {
                init_prefix_args: vec!["--print".to_string()],
                resume_prefix_args: vec!["--print".to_string()],
                session_id_flag: Some("--session-id".to_string()),
                resume_flag: Some("--resume".to_string()),
            }),
        },
        HarnessCommandSpec {
            id: "copilot".to_string(),
            label: "Copilot CLI".to_string(),
            executable: crate::setup::copilot::EXECUTABLE.to_string(),
            // Copilot rejects positional prompts outright: non-interactive
            // one-shots are `--prompt <text>` and interactive-with-prompt is
            // `--interactive <text>`. Both ride the `=` form via
            // `prompt_args`. Verified against the installed copilot CLI.
            prompt_flag: Some(crate::setup::copilot::PROMPT_FLAG.to_string()),
            interactive_prompt_flag: Some("--interactive".to_string()),
            interactive_prompt_prefix_args: Vec::new(),
            // Copilot colorizes whenever it sees a TTY, and Coven runs
            // non-interactive launches under a PTY — mirror codex's
            // `--color never` hygiene. Interactive launches keep color.
            non_interactive_prompt_prefix_args: crate::setup::copilot::NON_INTERACTIVE_PREFIX_ARGS
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect(),
            install_hint: crate::setup::copilot::INSTALL_GUIDANCE.to_string(),
            source: "bundled".to_string(),
            manifest_path: None,
            // Copilot has no system-prompt flag; identity is injected as a
            // bracketed preamble prepended to the prompt.
            system_prompt_flag: None,
            // `copilot --model <MODEL>` selects the model (`auto` lets
            // Copilot pick). Verified against the installed copilot CLI.
            model_flag: Some("--model".to_string()),
            model_arg_template: None,
            model_id_transform: ModelIdTransform::StripProvider,
            // Copilot's permission surface is boolean/multi-token flags, so
            // the argv-list sandbox form applies: full → `--allow-all`
            // (tools, paths, and URLs), read-only → deny file writes and
            // shell outright (deny rules beat every allow rule; reads stay
            // natively allowed and any other tool prompt auto-denies in
            // non-interactive mode). Verified against the installed copilot
            // CLI: `--allow-all` wrote a file, the deny pair blocked it.
            sandbox: Some(SandboxMapping::Args {
                full_args: vec!["--allow-all".to_string()],
                read_only_args: vec![
                    "--deny-tool".to_string(),
                    "write".to_string(),
                    "--deny-tool".to_string(),
                    "shell".to_string(),
                ],
            }),
            // `copilot --add-dir <DIR>` (repeatable): additional directories
            // the harness may access beyond its cwd. Verified against the
            // installed copilot CLI.
            add_dir_flag: Some("--add-dir".to_string()),
            // One-shot `copilot --prompt` only: no stream-json stdin mode.
            // `--session-id <uuid>` pre-assigns the session id on a fresh
            // launch; think/speed map to `--effort` (see
            // `launch_option_args`).
            capabilities: Capabilities {
                stream: false,
                preassigned_session_id: true,
                think: true,
                speed: true,
            },
            stream_args: None,
            stream_protocol: StreamProtocol::default(),
            effort_flag: Some("--effort".to_string()),
            models_command: None,
            continuity_args: Some(ContinuityArgs {
                init_prefix_args: vec!["--no-color".to_string()],
                resume_prefix_args: vec!["--no-color".to_string()],
                // `--session-id` serves both launches: it creates a fresh
                // session under a chosen UUID and resumes an existing one
                // (`--resume` only binds its value as `--resume=<id>`, which
                // the token-pair continuity form can't emit). A resume
                // against a wiped store self-heals into a fresh session with
                // the same id instead of erroring. Verified against the
                // installed copilot CLI.
                session_id_flag: Some("--session-id".to_string()),
                resume_flag: Some("--session-id".to_string()),
            }),
        },
    ]
}

/// Snapshot of the process-environment inputs that drive external adapter
/// resolution. Production takes the snapshot once via [`AdapterEnv::from_process`];
/// tests construct values directly so they never mutate process env
/// (`set_var`/`remove_var` race with every other env read in the binary).
#[derive(Debug, Default)]
#[doc(hidden)]
pub struct AdapterEnv {
    /// Resolved Coven home (root of the trusted `adapters/` directory).
    #[doc(hidden)]
    pub coven_home: Option<PathBuf>,
    /// Value of [`EXTERNAL_ADAPTER_MANIFEST_ENV`].
    #[doc(hidden)]
    pub manifest_path: Option<std::ffi::OsString>,
    /// Value of [`EXTERNAL_ADAPTER_DIRS_ENV`].
    #[doc(hidden)]
    pub adapter_dirs: Option<std::ffi::OsString>,
}

impl AdapterEnv {
    #[doc(hidden)]
    pub fn from_process() -> Self {
        Self {
            coven_home: coven_home_from_process_env(),
            manifest_path: env::var_os(EXTERNAL_ADAPTER_MANIFEST_ENV),
            adapter_dirs: env::var_os(EXTERNAL_ADAPTER_DIRS_ENV),
        }
    }
}

pub fn configured_harness_specs() -> Result<Vec<HarnessCommandSpec>> {
    configured_harness_specs_from(&AdapterEnv::from_process())
}

#[doc(hidden)]
pub fn configured_harness_specs_from(adapter_env: &AdapterEnv) -> Result<Vec<HarnessCommandSpec>> {
    let mut specs = built_in_harness_specs();
    specs.extend(external_harness_specs(adapter_env)?);
    Ok(specs)
}

pub fn configured_harnesses() -> Result<Vec<HarnessSummary>> {
    configured_harnesses_from(&AdapterEnv::from_process())
}

#[doc(hidden)]
pub fn configured_harnesses_from(adapter_env: &AdapterEnv) -> Result<Vec<HarnessSummary>> {
    Ok(configured_harness_specs_from(adapter_env)?
        .into_iter()
        .map(HarnessSummary::from_spec)
        .collect())
}

#[doc(hidden)]
pub fn configured_chat_harnesses() -> Result<Vec<ChatHarnessSummary>> {
    configured_chat_harnesses_from(&AdapterEnv::from_process())
}

#[doc(hidden)]
pub fn configured_chat_harnesses_from(adapter_env: &AdapterEnv) -> Result<Vec<ChatHarnessSummary>> {
    Ok(configured_harness_specs_from(adapter_env)?
        .into_iter()
        .map(ChatHarnessSummary::from_spec)
        .collect())
}

#[doc(hidden)]
pub fn built_in_chat_harnesses() -> Vec<ChatHarnessSummary> {
    built_in_harness_specs()
        .into_iter()
        .map(ChatHarnessSummary::from_spec)
        .collect()
}

pub fn unsupported_harness_message(harness_id: &str, configured_ids: &[&str]) -> String {
    let configured = if configured_ids.is_empty() {
        "(none)".to_string()
    } else {
        configured_ids.join(", ")
    };
    // A second installable recipe (grok, alongside hermes) makes a single
    // hardcoded "To use Hermes..." sentence wrong for every other recipe;
    // this stays data-driven off the same `known_adapter_manifest` map the
    // install/doctor commands already consult.
    let recipe_hint = if known_adapter_manifest(harness_id).is_some() {
        format!(
            "To use it, run `coven adapter install {harness_id}`, then `coven adapter doctor {harness_id}`."
        )
    } else {
        format!(
            "Known installable adapter recipes: {}.",
            known_adapter_recipe_names().join(", ")
        )
    };
    format!(
        "unsupported harness `{harness_id}`. Configured harnesses: {configured}. \
{recipe_hint} \
For other external harnesses, create a trusted adapter manifest under COVEN_HOME/{TRUSTED_ADAPTERS_DIR_NAME} \
or set {EXTERNAL_ADAPTER_MANIFEST_ENV} / {EXTERNAL_ADAPTER_DIRS_ENV} before starting Coven."
    )
}

#[doc(hidden)]
pub fn external_harness_specs(adapter_env: &AdapterEnv) -> Result<Vec<HarnessCommandSpec>> {
    let built_ins = built_in_harness_specs();
    let mut specs = Vec::new();
    let mut ids: HashSet<String> = built_ins.iter().map(|spec| spec.id.clone()).collect();

    for manifest in external_adapter_manifest_sources(adapter_env) {
        for spec in manifest.load_specs(&built_ins)? {
            if !ids.insert(spec.id.clone()) {
                // First manifest wins. A repeated id (the same adapter
                // scaffolded into two configured dirs, say) must not brick
                // every `coven run`: skip the later copy and say so.
                eprintln!(
                    "warning: ignoring external harness adapter `{}` in {}: \
                     the id duplicates an adapter that was already loaded",
                    spec.id,
                    manifest.path().display()
                );
                continue;
            }
            specs.push(spec);
        }
    }
    Ok(specs)
}

#[derive(Debug)]
#[doc(hidden)]
pub enum AdapterManifestSource {
    Path(PathBuf),
    TrustedRecipe {
        path: PathBuf,
        manifest: &'static str,
    },
}

impl AdapterManifestSource {
    #[doc(hidden)]
    pub fn path(&self) -> &Path {
        match self {
            Self::Path(path) | Self::TrustedRecipe { path, .. } => path,
        }
    }

    #[doc(hidden)]
    pub fn load_specs(&self, built_ins: &[HarnessCommandSpec]) -> Result<Vec<HarnessCommandSpec>> {
        match self {
            Self::Path(path) => load_external_harness_specs(path, built_ins),
            Self::TrustedRecipe { path, manifest } => {
                parse_external_harness_specs(manifest, path, built_ins)
            }
        }
    }
}

#[doc(hidden)]
pub fn external_adapter_manifest_sources(adapter_env: &AdapterEnv) -> Vec<AdapterManifestSource> {
    let mut sources = Vec::new();

    if let Some(coven_home) = adapter_env.coven_home.as_deref() {
        sources.extend(trusted_adapter_manifest_sources(coven_home));
    }

    if let Some(manifest_path) = adapter_env.manifest_path.as_deref() {
        sources.push(explicit_adapter_manifest_source(PathBuf::from(
            manifest_path,
        )));
    }

    if let Some(dir_list) = adapter_env.adapter_dirs.as_deref() {
        for dir in env::split_paths(dir_list) {
            sources.extend(
                adapter_manifest_paths_in_dir(&dir)
                    .into_iter()
                    .map(AdapterManifestSource::Path),
            );
        }
    }

    let mut seen = HashSet::new();
    sources
        .into_iter()
        .filter(|source| seen.insert(source.path().to_path_buf()))
        .collect()
}

#[doc(hidden)]
pub fn explicit_adapter_manifest_source(path: PathBuf) -> AdapterManifestSource {
    if fs::symlink_metadata(&path).is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound) {
        let mut marker = path.as_os_str().to_os_string();
        marker.push(SHADOWED_BUILTIN_MANIFEST_SUFFIX);
        let marker = PathBuf::from(marker);
        if fs::symlink_metadata(&marker).is_ok_and(|metadata| metadata.file_type().is_file()) {
            eprintln!(
                "warning: harness adapter manifest {} was quarantined after its adapter became \
                 built-in; loading {} instead",
                path.display(),
                marker.display()
            );
            return AdapterManifestSource::Path(marker);
        }
    }
    AdapterManifestSource::Path(path)
}

pub fn trusted_adapter_dir(coven_home: &Path) -> PathBuf {
    coven_home.join(TRUSTED_ADAPTERS_DIR_NAME)
}

pub fn trusted_adapter_manifest_path(coven_home: &Path, adapter_id: &str) -> PathBuf {
    trusted_adapter_dir(coven_home).join(format!("{adapter_id}.json"))
}

#[doc(hidden)]
pub fn trusted_adapter_manifest_sources(coven_home: &Path) -> Vec<AdapterManifestSource> {
    known_adapter_recipe_names()
        .iter()
        .filter_map(|adapter_id| {
            let path = trusted_adapter_manifest_path(coven_home, adapter_id);
            let manifest = known_adapter_manifest(adapter_id)?;
            trusted_adapter_manifest_matches_recipe(&path, adapter_id)
                .then_some(AdapterManifestSource::TrustedRecipe { path, manifest })
        })
        .collect()
}

pub fn trusted_adapter_manifest_matches_recipe(path: &Path, adapter_id: &str) -> bool {
    let Some(expected) = known_adapter_manifest(adapter_id) else {
        return false;
    };
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.file_type().is_file() {
        return false;
    }
    if !trusted_adapter_manifest_size_is_candidate(adapter_id, metadata.len()) {
        return false;
    }
    fs::read_to_string(path).is_ok_and(|actual| {
        actual == expected
            || legacy_adapter_manifests(adapter_id)
                .iter()
                .any(|legacy| actual == *legacy)
    })
}

#[doc(hidden)]
pub fn coven_home_from_process_env() -> Option<PathBuf> {
    crate::paths::coven_home_dir().ok()
}

#[doc(hidden)]
pub fn adapter_manifest_paths_in_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
        })
        .collect();
    paths.sort();
    paths
}

pub fn known_adapter_manifest(adapter_id: &str) -> Option<&'static str> {
    match adapter_id {
        "agy" => Some(AGY_ADAPTER_MANIFEST),
        "grok" => Some(GROK_BUILD_ADAPTER_MANIFEST),
        "hermes" => Some(HERMES_ADAPTER_MANIFEST),
        "opencode" => Some(OPENCODE_ADAPTER_MANIFEST),
        _ => None,
    }
}

#[doc(hidden)]
pub fn legacy_adapter_manifests(adapter_id: &str) -> &'static [&'static str] {
    // PR #465 established the safe compatibility boundary for Hermes: accept
    // only exact previously trusted bytes, then execute the current recipe in
    // memory. Apply that same migration rule to every updated trusted recipe.
    match adapter_id {
        "agy" => &[LEGACY_AGY_ADAPTER_MANIFEST],
        "grok" => &[LEGACY_GROK_BUILD_ADAPTER_MANIFEST],
        "hermes" => &[
            LEGACY_HERMES_ADAPTER_MANIFEST,
            CAVE_HERMES_POSIX_1_0_2_MANIFEST,
            CAVE_HERMES_WINDOWS_1_0_2_MANIFEST,
        ],
        "opencode" => &[LEGACY_OPENCODE_ADAPTER_MANIFEST],
        _ => &[],
    }
}

#[doc(hidden)]
pub fn trusted_adapter_manifest_size_is_candidate(adapter_id: &str, size: u64) -> bool {
    known_adapter_manifest(adapter_id)
        .into_iter()
        .chain(legacy_adapter_manifests(adapter_id).iter().copied())
        .any(|manifest| manifest.len() as u64 == size)
}

// Google's Antigravity CLI (`agy`) is documented at
// https://antigravity.google/docs/cli/headless and
// https://antigravity.google/docs/cli/reference. The flags below were
// checked against the `agy` 1.5.25 binary with no login, then against a
// signed-in `agy` 1.5.27 (#1945; captures in tests/fixtures/agy/1.5.27):
//
// - The prompt is the VALUE of `--print` (`-p`, `--prompt`). agy exits 2 on a
//   stray positional argument, so the `-- <prompt>` form cannot be used. The
//   `=` form keeps a prompt that starts with `-` as the prompt.
// - `--output-format text` is agy's default; it is pinned so a changed
//   default cannot turn stdout into JSON.
// - agy has no system-prompt flag, so familiar identity is prepended to the
//   prompt, and no flag assigns a session id, so no continuity is declared.
// - Stream mode is agy's own `stream-json` (`event`-keyed lines, not
//   Claude's `type`-keyed frames), declared as `stream_protocol` and
//   translated by `crate::agy_stream`. A stream session takes prompts on
//   stdin; agy drops a `--print` prompt when `--input-format stream-json` is
//   set, and `-p` would take the next flag as its prompt, so stream launches
//   carry no prompt argument. The translation is tested against real
//   captures.
// - agy puts no reasoning text in its stream, only a thinking-token count.
// - `--effort` takes `low` through `max` depending on the model; Coven's
//   `--think` and `--speed` reach `low`, `medium`, and `high`. `--model`
//   takes a family (`gemini-4-neon`) or an id with the effort in it
//   (`gemini-4-neon-high`). agy exits 1 when `--effort` contradicts the
//   id's effort, and the Orchestrator models refuse `--effort`, so pair
//   `--think`/`--speed` with a family.
// - `agy models` lists the model slugs the signed-in account can use, and
//   fails with a sign-in message otherwise.
//
// Permission caveats, for whoever edits the mapping:
//
// - Full is `--mode accept-edits`, the maintainer's choice
//   (OpenCoven/coven-cave#6850). Signed in, 1.5.27 let file edits run in the
//   working directory and each `--add-dir`, and denied edits elsewhere and
//   every shell command. `--dangerously-skip-permissions` allowed all of
//   them, and `--sandbox` let a denied command retry unsandboxed, so neither
//   is used.
// - Google documents no read-only switch. Read-only passes session-only
//   deny rules. Signed in, 1.5.27 denied a file write and a shell command
//   under them (and did not list either in `denied_actions`). Browser, MCP
//   and other tools are not covered by a verified rule.
// - With `--permission` omitted, agy runs its default mode, in which 1.5.27
//   confined file edits to the workspace but let shell commands write
//   anywhere: wider than `full`. The omitted-means-full convention on
//   `HarnessLaunchOptions::permission` does not describe agy.
//   `docs/harnesses/antigravity-cli.md` says so.
// - Under any mapping, a headless agy stops a turn's other parallel tool
//   calls after one is denied, and still reports them `DONE` without
//   running them.
//
// Keep this as an experimental opt-in recipe until the checklist on that page
// is complete.
//
// The keys follow the order of the coven-runtimes registry entry
// (OpenCoven/coven-runtimes#52), so the manifest Cave writes from that
// registry into COVEN_HOME/adapters/agy.json is byte-identical to this
// recipe and trusted without COVEN_HARNESS_ADAPTER_DIRS. Keep the order.
// Keep the previous 0.1.0 manifest bytes (also written by Cave from
// OpenCoven/coven-runtimes#52) in `LEGACY_AGY_ADAPTER_MANIFEST` so existing
// `COVEN_HOME/adapters/agy.json` files stay trusted and execute the current
// recipe in memory.
const LEGACY_AGY_ADAPTER_MANIFEST: &str = r#"{
  "adapters": [
    {
      "id": "agy",
      "label": "Antigravity CLI",
      "executable": "agy",
      "interactive_prompt_prefix_args": [],
      "non_interactive_prompt_prefix_args": [
        "--output-format",
        "text"
      ],
      "prompt_flag": "--print",
      "interactive_prompt_flag": "--prompt-interactive",
      "install_hint": "Install Google's Antigravity CLI by following https://antigravity.google/docs/getting-started?tab=cli. Make sure `agy` is on PATH and sign in once by running `agy` interactively, then retry `coven adapter doctor agy`.",
      "model_flag": "--model",
      "capabilities": {
        "stream": true,
        "preassigned_session_id": false,
        "think": true,
        "speed": true
      },
      "sandbox": {
        "full_args": [
          "--mode",
          "accept-edits"
        ],
        "read_only_args": [
          "--settings={\"permissions\":{\"deny\":[\"write_file(*)\",\"command(*)\"]}}"
        ]
      },
      "stream_args": {
        "prefix_args": [
          "--output-format",
          "stream-json",
          "--input-format",
          "stream-json"
        ]
      },
      "add_dir_flag": "--add-dir",
      "stream_protocol": "agy-stream-json",
      "effort_flag": "--effort",
      "models_command": [
        "models"
      ],
      "version": "0.1.0",
      "homepage": "https://antigravity.google/docs/cli/headless",
      "description": "Google Antigravity CLI adapter. One-shot headless runs use `--print=<prompt>` in text output mode. Stream sessions use agy's `stream-json` on stdin and stdout, translated to the frames Coven's stream consumers read, so tool calls and token usage are visible; agy reports a thinking-token count but no reasoning text. `--think` and `--speed` map to `--effort`; `agy models` lists the available models. Full permission maps to `--mode accept-edits`: file edits in the workspace run and shell commands are denied. Read-only maps to session-only `--settings` deny rules for file writes and commands. No continuity across launches."
    }
  ]
}
"#;

#[doc(hidden)]
pub const AGY_ADAPTER_MANIFEST: &str = r#"{
  "adapters": [
    {
      "id": "agy",
      "label": "Antigravity CLI",
      "executable": "agy",
      "interactive_prompt_prefix_args": [],
      "non_interactive_prompt_prefix_args": [
        "--output-format",
        "text",
        "--disable-slash-commands"
      ],
      "prompt_flag": "--print",
      "interactive_prompt_flag": "--prompt-interactive",
      "install_hint": "Install Google's Antigravity CLI by following https://antigravity.google/docs/getting-started?tab=cli. Make sure `agy` is on PATH and sign in with `agy login`, then retry `coven adapter doctor agy`.",
      "model_flag": "--model",
      "capabilities": {
        "stream": true,
        "preassigned_session_id": false,
        "think": true,
        "speed": true
      },
      "sandbox": {
        "full_args": [
          "--mode",
          "accept-edits"
        ],
        "read_only_args": [
          "--settings={\"permissions\":{\"deny\":[\"write_file(*)\",\"command(*)\"]}}"
        ]
      },
      "stream_args": {
        "prefix_args": [
          "--output-format",
          "stream-json",
          "--input-format",
          "stream-json",
          "--disable-slash-commands"
        ],
        "resume_flag": "--conversation"
      },
      "continuity_args": {
        "resume_flag": "--conversation"
      },
      "add_dir_flag": "--add-dir",
      "stream_protocol": "agy-stream-json",
      "effort_flag": "--effort",
      "models_command": [
        "models"
      ],
      "version": "0.2.0",
      "homepage": "https://antigravity.google/docs/cli/headless",
      "description": "Google Antigravity CLI adapter. One-shot headless runs use `--print=<prompt>` in text output mode with `--disable-slash-commands`. Stream sessions use agy's `stream-json` on stdin and stdout, translated to the frames Coven's stream consumers read, so tool calls and token usage are visible; agy reports a thinking-token count but no reasoning text. `--think` and `--speed` map to `--effort` when the selected model does not already fix an effort level; `agy models` lists the available models. Full permission maps to `--mode accept-edits`: file edits in the workspace run and shell commands are denied. Read-only maps to session-only `--settings` deny rules for file writes and commands. Resumes captured conversations via `--conversation`."
    }
  ]
}
"#;

// Grok Build's CLI is documented at https://docs.x.ai/build/cli/reference.
// Coven runs it through its `--output-format plain` headless mode (Grok's
// own default): per Grok Build's public source, that mode's stdout carries
// only the final response text — reasoning ("thought") content is dropped
// before it ever reaches stdout, and every other event (errors, compaction
// notices, max-turns) is routed to stderr. That means Coven treats Grok like
// any other one-shot CLI (Codex, Hermes): no protocol translation needed.
//
// Permission caveat: per Grok Build's public source, its headless runner
// never blocks on approvals — any tool call that would prompt is
// auto-cancelled and reported to the model, which continues the turn. So
// with `--permission` omitted, headless Grok stays in its `default` mode
// and silently cancels every non-auto-approved (i.e. mutating) call —
// nothing like Full. The omitted-means-Full convention documented on
// `HarnessLaunchOptions::permission` therefore does not extend to Grok,
// and `docs/harnesses/grok-build.md` tells users to always pass
// `--permission` explicitly. (The flag itself only activates
// `bypassPermissions` and `default`; `plan`/`dontAsk`/`acceptEdits` are
// accepted for compatibility but are settings-file-only, so those modes
// are unreachable from a manifest.)
//
// Keep this as an opt-in trusted recipe until maintainers promote it into
// the bundled harness set.
#[doc(hidden)]
pub const GROK_BUILD_ADAPTER_MANIFEST: &str = r#"{
  "adapters": [
    {
      "id": "grok",
      "label": "Grok Build",
      "executable": "grok",
      "interactive_prompt_prefix_args": [
        "--no-auto-update",
        "--no-alt-screen",
        "--output-format",
        "plain"
      ],
      "non_interactive_prompt_prefix_args": [
        "--no-auto-update",
        "--no-alt-screen",
        "--output-format",
        "plain"
      ],
      "prompt_flag": "--single",
      "interactive_prompt_flag": "--single",
      "install_hint": "Install Grok Build by following xAI's official instructions at https://docs.x.ai/build/overview. Make sure `grok` is on PATH and run `grok login` (or set XAI_API_KEY for headless auth), then retry `coven adapter doctor grok`.",
      "system_prompt_flag": "--rules",
      "model_flag": "--model",
      "capabilities": {
        "stream": false,
        "preassigned_session_id": true,
        "think": false,
        "speed": false
      },
      "sandbox": {
        "full_args": [
          "--permission-mode",
          "bypassPermissions",
          "--sandbox",
          "off"
        ],
        "read_only_args": [
          "--permission-mode",
          "default",
          "--sandbox",
          "read-only"
        ]
      },
      "continuity_args": {
        "init_prefix_args": [
          "--no-auto-update",
          "--no-alt-screen",
          "--output-format",
          "plain"
        ],
        "resume_prefix_args": [
          "--no-auto-update",
          "--no-alt-screen",
          "--output-format",
          "plain"
        ],
        "session_id_flag": "--session-id",
        "resume_flag": "--resume"
      },
      "version": "1.0.0",
      "homepage": "https://docs.x.ai/build/cli/headless-scripting",
      "description": "xAI Grok Build adapter. Finite one-shot headless runs via `--single=<prompt>` in Grok's plain output mode (`--output-format plain`, its own default): stdout carries only the final response text, reasoning is dropped at the source, and errors go to stderr — no event protocol or translation layer. Session pre-assignment via `--session-id`, cold-start resume via `--resume`. Permission mapping uses the argv-list sandbox form to drive both `--permission-mode` and `--sandbox`. No stream mode: every turn is a fresh process."
    }
  ]
}
"#;

#[doc(hidden)]
pub const LEGACY_GROK_BUILD_ADAPTER_MANIFEST: &str = r#"{
  "adapters": [
    {
      "id": "grok",
      "label": "Grok Build",
      "executable": "grok",
      "interactive_prompt_prefix_args": ["--no-auto-update", "--no-alt-screen", "--output-format", "plain"],
      "non_interactive_prompt_prefix_args": ["--no-auto-update", "--no-alt-screen", "--output-format", "plain"],
      "install_hint": "Install Grok Build with the official installer: `curl -fsSL https://x.ai/cli/install.sh | bash` (macOS/Linux) or `irm https://x.ai/cli/install.ps1 | iex` (Windows PowerShell) — see https://docs.x.ai/build. Make sure `grok` is on PATH and run `grok login` (or set XAI_API_KEY for headless auth), then retry `coven adapter doctor grok`.",
      "system_prompt_flag": "--rules",
      "prompt_flag": "--single",
      "interactive_prompt_flag": "--single",
      "model_flag": "--model",
      "capabilities": {
        "stream": false,
        "preassigned_session_id": true,
        "think": false,
        "speed": false
      },
      "sandbox": {
        "full_args": ["--permission-mode", "bypassPermissions", "--sandbox", "off"],
        "read_only_args": ["--permission-mode", "default", "--sandbox", "read-only"]
      },
      "continuity_args": {
        "init_prefix_args": ["--no-auto-update", "--no-alt-screen", "--output-format", "plain"],
        "resume_prefix_args": ["--no-auto-update", "--no-alt-screen", "--output-format", "plain"],
        "session_id_flag": "--session-id",
        "resume_flag": "--resume"
      }
    }
  ]
}
"#;

#[doc(hidden)]
pub const HERMES_ADAPTER_MANIFEST: &str = r#"{
  "adapters": [
    {
      "id": "hermes",
      "label": "Hermes Agent",
      "executable": "hermes",
      "interactive_prompt_prefix_args": [
        "chat",
        "--source",
        "coven"
      ],
      "non_interactive_prompt_prefix_args": [
        "chat",
        "--source",
        "coven",
        "-Q"
      ],
      "prompt_flag": "--query",
      "interactive_prompt_flag": "--query",
      "install_hint": "Install and complete setup for Hermes Agent from https://github.com/NousResearch/hermes-agent, then ensure the native `hermes` executable resolves on PATH.",
      "model_flag": "--model",
      "model_id_transform": "preserve",
      "capabilities": {
        "stream": false,
        "preassigned_session_id": false,
        "think": false,
        "speed": false
      },
      "version": "1.0.3",
      "description": "Hermes adapter using the native `hermes chat` executable and `--query` prompt binding while preserving provider-qualified model IDs."
    }
  ]
}
"#;

#[doc(hidden)]
pub const LEGACY_HERMES_ADAPTER_MANIFEST: &str = r#"{
  "adapters": [
    {
      "id": "hermes",
      "label": "Hermes Agent",
      "executable": "hermes-coven",
      "interactive_prompt_prefix_args": ["chat", "--source", "coven"],
      "non_interactive_prompt_prefix_args": ["chat", "--source", "coven", "-Q"],
      "install_hint": "Install Hermes Agent, add it to PATH, install the hermes-coven shim, and complete Hermes setup before using this adapter.",
      "system_prompt_flag": null,
      "model_flag": "--model"
    }
  ]
}
"#;

// Cave PR #3704 rendered Hermes 1.0.2 differently on POSIX and Windows.
// Trust only those exact historical documents, then execute the current recipe.
#[doc(hidden)]
pub const CAVE_HERMES_POSIX_1_0_2_MANIFEST: &str = r#"{
  "adapters": [
    {
      "id": "hermes",
      "label": "Hermes Agent",
      "executable": "hermes-coven",
      "interactive_prompt_prefix_args": [
        "chat",
        "--source",
        "coven"
      ],
      "non_interactive_prompt_prefix_args": [
        "chat",
        "--source",
        "coven",
        "-Q"
      ],
      "install_hint": "Install Hermes Agent, add it to PATH, install the hermes-coven shim, and complete Hermes setup before using this adapter.",
      "model_flag": "--model",
      "capabilities": {
        "stream": false,
        "preassigned_session_id": false,
        "think": false,
        "speed": false
      },
      "version": "1.0.2",
      "description": "Hermes adapter with native model forwarding. Uses the hermes-coven shim so the harness trailing positional prompt is remapped to hermes chat -q/--query without changing model arguments."
    }
  ]
}
"#;

#[doc(hidden)]
pub const CAVE_HERMES_WINDOWS_1_0_2_MANIFEST: &str = r#"{
  "adapters": [
    {
      "id": "hermes",
      "label": "Hermes Agent",
      "executable": "hermes",
      "interactive_prompt_prefix_args": [
        "chat",
        "--source",
        "coven"
      ],
      "non_interactive_prompt_prefix_args": [
        "chat",
        "--source",
        "coven",
        "-Q"
      ],
      "install_hint": "Install Hermes Agent, add it to PATH, and complete Hermes setup before using this adapter.",
      "model_flag": "--model",
      "capabilities": {
        "stream": false,
        "preassigned_session_id": false,
        "think": false,
        "speed": false
      },
      "version": "1.0.2",
      "description": "Hermes adapter with native model forwarding and prompt-flag routing for Windows.",
      "prompt_flag": "-q",
      "interactive_prompt_flag": "-q"
    }
  ]
}
"#;

// OpenCode's adapter recipe, kept byte-identical to the accepted
// `coven-runtimes` registry manifest (`registry/runtimes/opencode/0.1.1.json`)
// so a Cave-installed `$COVEN_HOME/adapters/opencode.json` passes the
// byte-equality trust check (`trusted_adapter_manifest_matches_recipe`) and
// `coven adapter install opencode` produces the same artifact the Cave does.
// Update both places together when the registry accepts a new version.
//
// OpenCode runs one-shot through `opencode run` and keeps all project
// configuration (system prompts, tools) in its own config files, so the
// recipe declares no system-prompt flag, no sandbox mapping, and no
// continuity args — chat resume is intentionally unavailable (see
// `docs/chat-persistence.md`).
#[doc(hidden)]
pub const OPENCODE_ADAPTER_MANIFEST: &str = r#"{
  "adapters": [
    {
      "id": "opencode",
      "label": "OpenCode",
      "executable": "opencode",
      "interactive_prompt_prefix_args": [
        "run"
      ],
      "non_interactive_prompt_prefix_args": [
        "run"
      ],
      "install_hint": "Install OpenCode from https://opencode.ai/docs/cli (e.g. `npm i -g opencode-ai`) and ensure `opencode` resolves on PATH. Verify with `opencode run --help` — the similarly-named Go app some package managers ship has no `run` subcommand and will not work.",
      "model_flag": "--model",
      "model_id_transform": "preserve",
      "capabilities": {
        "stream": false,
        "preassigned_session_id": false,
        "think": false,
        "speed": false
      },
      "version": "0.1.1",
      "homepage": "https://opencode.ai",
      "description": "OpenCode runtime adapter for Coven. Drives `opencode run` in both native launch modes and preserves provider-qualified model IDs; system prompts and tools are configured via project config (AGENTS.md / opencode.json)."
    }
  ]
}
"#;

#[doc(hidden)]
pub const LEGACY_OPENCODE_ADAPTER_MANIFEST: &str = r#"{
  "adapters": [
    {
      "id": "opencode",
      "label": "OpenCode",
      "executable": "opencode",
      "interactive_prompt_prefix_args": [
        "run"
      ],
      "non_interactive_prompt_prefix_args": [
        "run"
      ],
      "install_hint": "Install OpenCode from https://opencode.ai/docs/cli (e.g. `npm i -g opencode-ai`) and ensure `opencode` resolves on PATH. Verify with `opencode run --help` — the similarly-named Go app some package managers ship has no `run` subcommand and will not work.",
      "model_flag": "--model",
      "capabilities": {
        "stream": false,
        "preassigned_session_id": false,
        "think": false,
        "speed": false
      },
      "version": "0.1.0",
      "homepage": "https://opencode.ai",
      "description": "OpenCode runtime adapter for Coven. Drives `opencode run` in non-interactive mode; system prompts and tools are configured via the OpenCode project config (AGENTS.md / opencode.json), not via CLI flags."
    }
  ]
}
"#;

pub fn known_adapter_recipe_names() -> &'static [&'static str] {
    &["agy", "grok", "hermes", "opencode"]
}

/// Executables that treat a following argument as a program to run.
///
/// A manifest declares `executable` plus argv prefixes, and Coven appends the
/// user's prompt as the trailing argument. For an ordinary harness binary that
/// prompt is inert data; for a shell or a language interpreter it is source
/// code, so `sh -c <prompt>` turns any prompt into command execution. The
/// trusted `COVEN_HOME/adapters` path is already pinned by byte-equality
/// against a shipped recipe, but manifests reaching us through
/// `COVEN_HARNESS_ADAPTER_MANIFEST` / `COVEN_HARNESS_ADAPTER_DIRS` are
/// arbitrary, so the interpreter check is what keeps that path safe.
///
/// This deliberately keys on the executable rather than on argv tokens: `-c`
/// is legitimate argv for non-interpreter runtimes (Codex-style
/// `-c model=<value>` via `model_arg_template`), so banning the token would
/// break working adapters while banning the interpreter does not.
#[doc(hidden)]
pub const INTERPRETER_EXECUTABLES: &[&str] = &[
    "ash",
    "bash",
    "busybox",
    "cmd",
    "command",
    "csh",
    "dash",
    "deno",
    "bun",
    "env",
    "eval",
    "exec",
    "fish",
    "ksh",
    "lua",
    "node",
    "osascript",
    "perl",
    "php",
    "powershell",
    "pwsh",
    "python",
    "python2",
    "python3",
    "rscript",
    "ruby",
    "sh",
    "tcsh",
    "wish",
    "zsh",
];

/// Flags that make the next argv token a program to evaluate.
///
/// Scoped to the two prompt-prefix vectors, which are the argv Coven appends
/// the prompt to. Other manifest argv (`model_arg_template`, sandbox mappings)
/// legitimately uses `-c` for non-interpreter runtimes and is not checked here.
#[doc(hidden)]
pub const PROMPT_EVALUATING_FLAGS: &[&str] = &["-c", "-e", "--eval", "--command", "-command", "/c"];

#[doc(hidden)]
pub fn is_interpreter_executable(executable: &str) -> bool {
    let lowered = executable.trim().to_ascii_lowercase();
    let stem = lowered.strip_suffix(".exe").unwrap_or(lowered.as_str());
    INTERPRETER_EXECUTABLES.contains(&stem)
}

#[doc(hidden)]
pub fn prompt_evaluating_flag(args: &[String]) -> Option<&String> {
    args.iter().find(|arg| {
        let trimmed = arg.trim();
        PROMPT_EVALUATING_FLAGS
            .iter()
            .any(|flag| trimmed.eq_ignore_ascii_case(flag))
    })
}

#[doc(hidden)]
pub fn load_external_harness_specs(
    path: &Path,
    built_ins: &[HarnessCommandSpec],
) -> Result<Vec<HarnessCommandSpec>> {
    let raw = fs::read_to_string(path).map_err(|err| {
        anyhow!(
            "failed to read harness adapter manifest {}: {err}",
            path.display()
        )
    })?;
    parse_external_harness_specs(&raw, path, built_ins)
}

#[doc(hidden)]
pub fn parse_external_harness_specs(
    raw: &str,
    path: &Path,
    built_ins: &[HarnessCommandSpec],
) -> Result<Vec<HarnessCommandSpec>> {
    let registry: ExternalHarnessAdapterRegistry = serde_json::from_str(raw).map_err(|err| {
        anyhow!(
            "failed to parse harness adapter manifest {}: {err}",
            path.display()
        )
    })?;
    registry
        .adapters
        .into_iter()
        .map(|adapter| adapter.into_spec(path, built_ins))
        // `Ok(None)` marks an adapter shadowed by a built-in harness: it is
        // skipped (built-in wins) rather than failing the whole registry.
        .filter_map(Result::transpose)
        .collect()
}

#[derive(Debug, Deserialize)]
#[doc(hidden)]
pub struct ExternalHarnessAdapterRegistry {
    #[serde(default)]
    #[doc(hidden)]
    pub adapters: Vec<ExternalHarnessAdapterSpec>,
}

#[derive(Debug, Deserialize)]
#[doc(hidden)]
pub struct ExternalHarnessAdapterSpec {
    #[doc(hidden)]
    pub id: String,
    #[doc(hidden)]
    pub label: String,
    #[doc(hidden)]
    pub executable: String,
    #[serde(alias = "interactivePromptPrefixArgs")]
    #[doc(hidden)]
    pub interactive_prompt_prefix_args: Vec<String>,
    #[serde(alias = "nonInteractivePromptPrefixArgs")]
    #[doc(hidden)]
    pub non_interactive_prompt_prefix_args: Vec<String>,
    #[doc(hidden)]
    pub install_hint: String,
    #[serde(default, alias = "systemPromptFlag")]
    #[doc(hidden)]
    pub system_prompt_flag: Option<String>,
    #[serde(default, alias = "promptFlag")]
    #[doc(hidden)]
    pub prompt_flag: Option<String>,
    #[serde(default, alias = "interactivePromptFlag")]
    #[doc(hidden)]
    pub interactive_prompt_flag: Option<String>,
    /// How this adapter takes a model selection. Declare `model_flag` for a
    /// simple `--flag <value>` pair, or `model_arg_template` for anything else
    /// (e.g. `"-c model={model}"`). Omit both and `coven run --model` is a
    /// warned no-op for this adapter rather than an error.
    #[serde(default, alias = "modelFlag")]
    #[doc(hidden)]
    pub model_flag: Option<String>,
    #[serde(default, alias = "modelArgTemplate")]
    #[doc(hidden)]
    pub model_arg_template: Option<String>,
    /// How provider-qualified model ids are forwarded. Omission preserves the
    /// legacy strip-provider behavior.
    #[serde(default, alias = "modelIdTransform")]
    #[doc(hidden)]
    pub model_id_transform: ModelIdTransform,
    /// Behavioral capabilities. Omitted fields default to the conservative
    /// baseline (all off), so legacy adapters deserialize unchanged.
    #[serde(default)]
    #[doc(hidden)]
    pub capabilities: Capabilities,
    /// Native sandbox/permission mapping (single-flag or argv-list form).
    /// Omit and `coven run --permission` stays a warned no-op.
    #[serde(default)]
    #[doc(hidden)]
    pub sandbox: Option<SandboxMapping>,
    /// CLI flag that trusts an additional directory (repeated per dir).
    /// Omit and `coven run --add-dir` stays a warned no-op.
    #[serde(default, alias = "addDirFlag")]
    #[doc(hidden)]
    pub add_dir_flag: Option<String>,
    /// Stream-json launch args. Required when `capabilities.stream`.
    #[serde(default, alias = "streamArgs")]
    #[doc(hidden)]
    pub stream_args: Option<StreamArgs>,
    /// One-shot non-interactive continuity args.
    #[serde(default, alias = "continuityArgs")]
    #[doc(hidden)]
    pub continuity_args: Option<ContinuityArgs>,
    /// Stream-mode wire format. Omit for Claude-shaped `stream-json`.
    #[serde(default, alias = "streamProtocol")]
    #[doc(hidden)]
    pub stream_protocol: StreamProtocol,
    /// CLI flag that takes a reasoning-effort level. Requires
    /// `capabilities.think` or `capabilities.speed`.
    #[serde(default, alias = "effortFlag")]
    #[doc(hidden)]
    pub effort_flag: Option<String>,
    /// Arguments that make the executable list its available models.
    #[serde(default, alias = "modelsCommand")]
    #[doc(hidden)]
    pub models_command: Option<Vec<String>>,
}

impl ExternalHarnessAdapterSpec {
    #[doc(hidden)]
    pub fn into_spec(
        self,
        manifest_path: &Path,
        built_ins: &[HarnessCommandSpec],
    ) -> Result<Option<HarnessCommandSpec>> {
        let id = self.id.trim().to_lowercase();
        if !valid_adapter_id(&id) {
            anyhow::bail!(
                "invalid harness adapter id `{}` in {}; use lowercase letters, digits, '.', '_' or '-'",
                self.id,
                manifest_path.display()
            );
        }
        if built_ins.iter().any(|spec| spec.id == id) {
            // A CLI upgrade can promote an adapter to built-in after a
            // manifest for it was scaffolded (copilot, coven-code). Treating
            // that as fatal bricked every `coven run` — including harnesses
            // the manifest never mentioned — so the built-in wins and the
            // stale manifest is skipped with a warning instead.
            eprintln!(
                "warning: ignoring external harness adapter `{id}` in {}: \
                 this Coven CLI ships `{id}` as a built-in harness. Delete the \
                 manifest to silence this warning.",
                manifest_path.display()
            );
            return Ok(None);
        }
        let executable = self.executable.trim().to_string();
        if executable.is_empty()
            || executable.contains('/')
            || executable.contains('\\')
            || executable.chars().any(char::is_whitespace)
        {
            anyhow::bail!(
                "external harness adapter `{id}` in {} has an invalid executable `{}`",
                manifest_path.display(),
                self.executable
            );
        }
        if is_interpreter_executable(&executable) {
            anyhow::bail!(
                "external harness adapter `{id}` in {} declares interpreter executable \
                 `{executable}`; Coven appends the prompt as a trailing argument, so an \
                 interpreter would execute it as code",
                manifest_path.display()
            );
        }
        for (field, args) in [
            (
                "interactive_prompt_prefix_args",
                &self.interactive_prompt_prefix_args,
            ),
            (
                "non_interactive_prompt_prefix_args",
                &self.non_interactive_prompt_prefix_args,
            ),
        ] {
            if let Some(flag) = prompt_evaluating_flag(args) {
                anyhow::bail!(
                    "external harness adapter `{id}` in {} has `{field}` containing \
                     prompt-evaluating flag `{flag}`; the prompt is appended to these args \
                     and must not be passed as code",
                    manifest_path.display()
                );
            }
        }
        if self.label.trim().is_empty() {
            anyhow::bail!(
                "external harness adapter `{id}` in {} must include a label",
                manifest_path.display()
            );
        }
        if self.install_hint.trim().is_empty() {
            anyhow::bail!(
                "external harness adapter `{id}` in {} must include an install_hint",
                manifest_path.display()
            );
        }
        if self
            .model_arg_template
            .as_deref()
            .is_some_and(|template| !template.trim().is_empty() && !template.contains("{model}"))
        {
            anyhow::bail!(
                "external harness adapter `{id}` in {} has a model_arg_template \
                 that must contain the `{{model}}` placeholder",
                manifest_path.display()
            );
        }
        let has_model_mechanism = self
            .model_flag
            .as_deref()
            .is_some_and(|flag| !flag.trim().is_empty())
            || self
                .model_arg_template
                .as_deref()
                .is_some_and(|template| !template.trim().is_empty());
        if self.model_id_transform == ModelIdTransform::Preserve && !has_model_mechanism {
            anyhow::bail!(
                "external harness adapter `{id}` in {} declares \
                 `model_id_transform: preserve` but no nonblank model_flag or \
                 model_arg_template",
                manifest_path.display()
            );
        }
        // Capability cross-checks, mirroring the shared spec's validation
        // rules (`coven_runtime_spec::validate_adapter`): a declared
        // capability must be launchable, and dead config is rejected.
        match (&self.stream_args, self.capabilities.stream) {
            (None, true) => anyhow::bail!(
                "external harness adapter `{id}` in {} declares `capabilities.stream` \
                 but no `stream_args`",
                manifest_path.display()
            ),
            (Some(_), false) => anyhow::bail!(
                "external harness adapter `{id}` in {} provides `stream_args` but \
                 `capabilities.stream` is false (dead config)",
                manifest_path.display()
            ),
            (Some(args), true) if args.prefix_args.iter().all(|t| t.trim().is_empty()) => {
                anyhow::bail!(
                    "external harness adapter `{id}` in {} declares stream mode but \
                     `stream_args.prefix_args` is empty",
                    manifest_path.display()
                )
            }
            _ => {}
        }
        if self.stream_protocol != StreamProtocol::default() && !self.capabilities.stream {
            anyhow::bail!(
                "external harness adapter `{id}` in {} declares `stream_protocol` but \
                 `capabilities.stream` is false (dead config)",
                manifest_path.display()
            );
        }
        let effort_flag = match self.effort_flag.as_deref().map(str::trim) {
            None => None,
            Some("") => anyhow::bail!(
                "external harness adapter `{id}` in {} declares an empty `effort_flag`",
                manifest_path.display()
            ),
            Some(_) if !self.capabilities.think && !self.capabilities.speed => anyhow::bail!(
                "external harness adapter `{id}` in {} provides `effort_flag` but declares \
                 neither `capabilities.think` nor `capabilities.speed` (dead config)",
                manifest_path.display()
            ),
            Some(flag) => Some(flag.to_string()),
        };
        if let Some(args) = &self.models_command {
            if args.is_empty() || args.iter().any(|arg| arg.trim().is_empty()) {
                anyhow::bail!(
                    "external harness adapter `{id}` in {} declares a `models_command` with \
                     no arguments or a blank argument",
                    manifest_path.display()
                );
            }
        }
        if let Some(args) = &self.continuity_args {
            if !args.has_init_launch() && !args.has_resume_launch() {
                anyhow::bail!(
                    "external harness adapter `{id}` in {} provides `continuity_args` but \
                     no usable init or resume launch args",
                    manifest_path.display()
                );
            }
            if args.session_id_flag().is_some() && !self.capabilities.preassigned_session_id {
                anyhow::bail!(
                    "external harness adapter `{id}` in {} provides \
                     `continuity_args.session_id_flag` but \
                     `capabilities.preassigned_session_id` is false (dead config)",
                    manifest_path.display()
                );
            }
        }
        let stream_session_id_flag = self
            .stream_args
            .as_ref()
            .and_then(|args| args.session_id_flag.as_deref())
            .map(str::trim)
            .filter(|flag| !flag.is_empty());
        let continuity_session_id_flag = self
            .continuity_args
            .as_ref()
            .and_then(ContinuityArgs::session_id_flag);
        if self.capabilities.preassigned_session_id
            && stream_session_id_flag.is_none()
            && continuity_session_id_flag.is_none()
        {
            anyhow::bail!(
                "external harness adapter `{id}` in {} declares \
                 `capabilities.preassigned_session_id` but no session id flag",
                manifest_path.display()
            );
        }
        match &self.sandbox {
            Some(SandboxMapping::Flag {
                flag,
                full,
                read_only,
            }) if flag.trim().is_empty()
                || full.trim().is_empty()
                || read_only.trim().is_empty() =>
            {
                anyhow::bail!(
                    "external harness adapter `{id}` in {} has an incomplete sandbox \
                     mapping (flag/full/read_only must be non-empty)",
                    manifest_path.display()
                )
            }
            Some(SandboxMapping::Args {
                full_args,
                read_only_args,
            }) if full_args.iter().all(|t| t.trim().is_empty())
                || read_only_args.iter().all(|t| t.trim().is_empty()) =>
            {
                anyhow::bail!(
                    "external harness adapter `{id}` in {} has an incomplete sandbox \
                     mapping (full_args/read_only_args need at least one non-empty token)",
                    manifest_path.display()
                )
            }
            _ => {}
        }
        Ok(Some(HarnessCommandSpec {
            id,
            label: self.label.trim().to_string(),
            executable,
            interactive_prompt_prefix_args: self.interactive_prompt_prefix_args,
            non_interactive_prompt_prefix_args: self.non_interactive_prompt_prefix_args,
            install_hint: self.install_hint.trim().to_string(),
            source: "manifest".to_string(),
            manifest_path: Some(manifest_path.to_string_lossy().into_owned()),
            system_prompt_flag: self
                .system_prompt_flag
                .map(|flag| flag.trim().to_string())
                .filter(|flag| !flag.is_empty()),
            prompt_flag: self
                .prompt_flag
                .map(|flag| flag.trim().to_string())
                .filter(|flag| !flag.is_empty()),
            interactive_prompt_flag: self
                .interactive_prompt_flag
                .map(|flag| flag.trim().to_string())
                .filter(|flag| !flag.is_empty()),
            model_flag: self
                .model_flag
                .map(|flag| flag.trim().to_string())
                .filter(|flag| !flag.is_empty()),
            model_arg_template: self
                .model_arg_template
                .map(|tmpl| tmpl.trim().to_string())
                .filter(|tmpl| !tmpl.is_empty()),
            model_id_transform: self.model_id_transform,
            sandbox: self.sandbox,
            add_dir_flag: self
                .add_dir_flag
                .map(|flag| flag.trim().to_string())
                .filter(|flag| !flag.is_empty()),
            capabilities: self.capabilities,
            stream_args: self.stream_args,
            stream_protocol: self.stream_protocol,
            effort_flag,
            models_command: self.models_command,
            continuity_args: self.continuity_args,
        }))
    }
}

#[doc(hidden)]
pub fn valid_adapter_id(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
        })
}

/// Test-only convenience: hermetic command construction against the built-in
/// spec set, with bypass off and identity program resolution, so unit tests
/// never read process env (COVEN_HARNESS_ADAPTER_*, COVEN_CLAUDE_BYPASS_*,
/// PATH/engine resolution).
#[doc(hidden)]
pub fn command_parts_for_harness(
    harness_id: &str,
    prompt: &str,
    mode: HarnessLaunchMode,
) -> Result<(String, Vec<String>)> {
    command_parts_with_specs(
        &built_in_harness_specs(),
        harness_id,
        prompt,
        mode,
        None,
        None,
        HarnessLaunchOptions::default(),
        false,
        false,
        |executable| executable.to_string(),
    )
}

/// Claude Code prompts before running tool calls that aren't pre-allowlisted.
/// Preserve those prompts by default so untrusted prompt text cannot silently
/// drive tool execution. Operators that run Claude in an explicitly trusted,
/// unattended environment may opt in to bypassing prompts with
/// `COVEN_CLAUDE_BYPASS_PERMISSIONS=1`.
pub fn claude_permission_bypass_enabled() -> bool {
    claude_permission_bypass_enabled_from_value(
        env::var(CLAUDE_BYPASS_PERMISSIONS_ENV).ok().as_deref(),
    )
}

#[doc(hidden)]
pub fn claude_permission_bypass_enabled_from_value(value: Option<&str>) -> bool {
    value
        .map(|value| {
            let value = value.trim();
            value == "1" || value.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

#[doc(hidden)]
pub fn with_claude_permission_flags_enabled(
    harness_id: &str,
    args: Vec<String>,
    bypass_enabled: bool,
) -> Vec<String> {
    if harness_id != "claude" || !bypass_enabled {
        return args;
    }
    let mut flagged = Vec::with_capacity(args.len() + 2);
    flagged.push("--permission-mode".to_string());
    flagged.push("bypassPermissions".to_string());
    flagged.extend(args);
    flagged
}

/// Build a harness command line, optionally injecting session-continuity
/// flags so the harness CLI resumes a prior conversation. Claude uses
/// `--session-id`/`--resume` (works in both NonInteractive and Stream
/// modes); codex uses `codex exec … resume <id>` for resume turns and
/// falls through to a fresh launch for the Init turn (since codex
/// auto-assigns its own session id, which the chat captures from
/// output later). Harnesses with no resume support ignore the hint and
/// fall back to one-shot args. See `docs/chat-persistence.md` for how
/// to extend this for new harnesses.
pub fn command_parts_for_harness_with_conversation(
    harness_id: &str,
    prompt: &str,
    mode: HarnessLaunchMode,
    hint: Option<&ConversationHint>,
    familiar: Option<&FamiliarContext>,
    options: HarnessLaunchOptions<'_>,
) -> Result<(String, Vec<String>)> {
    command_parts_for_harness_with_conversation_inner(
        harness_id, prompt, mode, hint, familiar, options, false,
    )
}

/// Build a one-shot Codex command whose `exec` subcommand is explicitly in
/// its supported JSONL mode. This belongs in command construction, rather
/// than a later argv scan, so user values such as `--model exec` or a prompt
/// literally equal to `--json` cannot be mistaken for syntax.
pub fn command_parts_for_codex_json_with_conversation(
    harness_id: &str,
    prompt: &str,
    mode: HarnessLaunchMode,
    hint: Option<&ConversationHint>,
    familiar: Option<&FamiliarContext>,
    options: HarnessLaunchOptions<'_>,
) -> Result<(String, Vec<String>)> {
    if harness_id != "codex" {
        anyhow::bail!("Codex JSON command construction requested for `{harness_id}`");
    }
    command_parts_for_harness_with_conversation_inner(
        harness_id, prompt, mode, hint, familiar, options, true,
    )
}

#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub fn command_parts_for_harness_with_conversation_inner(
    harness_id: &str,
    prompt: &str,
    mode: HarnessLaunchMode,
    hint: Option<&ConversationHint>,
    familiar: Option<&FamiliarContext>,
    options: HarnessLaunchOptions<'_>,
    codex_json: bool,
) -> Result<(String, Vec<String>)> {
    command_parts_with_specs(
        &configured_harness_specs()?,
        harness_id,
        prompt,
        mode,
        hint,
        familiar,
        options,
        codex_json,
        claude_permission_bypass_enabled(),
        spawn_executable_for_platform,
    )
}

/// The command for a Runtime Authority envelope launch (coven#857).
///
/// The envelope fixes every argument that decides what the session can do.
/// Only content is added: the model, the familiar's identity, and the prompt
/// behind an options terminator. The permission bypass
/// (`COVEN_CLAUDE_BYPASS_PERMISSIONS`), sandbox, add-dir and launch-policy
/// options never apply, because any of them could widen the envelope.
pub fn command_parts_for_envelope(
    harness_id: &str,
    envelope_args: &[&str],
    prompt: &str,
    familiar: Option<&FamiliarContext>,
    model: Option<&str>,
) -> Result<(String, Vec<String>)> {
    envelope_command_parts_with_specs(
        &configured_harness_specs()?,
        harness_id,
        envelope_args,
        prompt,
        familiar,
        model,
        spawn_executable_for_platform,
    )
}

/// Environment-free core of [`command_parts_for_envelope`]. Nothing in it can
/// read the bypass switch.
#[doc(hidden)]
pub fn envelope_command_parts_with_specs(
    specs: &[HarnessCommandSpec],
    harness_id: &str,
    envelope_args: &[&str],
    prompt: &str,
    familiar: Option<&FamiliarContext>,
    model: Option<&str>,
    resolve_program: impl Fn(&str) -> String,
) -> Result<(String, Vec<String>)> {
    let configured_ids = specs
        .iter()
        .map(|spec| spec.id.as_str())
        .collect::<Vec<_>>();
    let spec = specs
        .iter()
        .find(|spec| spec.id == harness_id)
        .ok_or_else(|| anyhow!(unsupported_harness_message(harness_id, &configured_ids)))?;
    let program = resolve_program(&spec.executable);
    let mut args: Vec<String> = envelope_args
        .iter()
        .map(|argument| (*argument).to_owned())
        .collect();
    if let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) {
        args.extend(spec.model_args(model)?);
    }
    let prompt = match (familiar, spec.system_prompt_flag.as_deref()) {
        (Some(familiar), Some(flag)) => {
            args.push(flag.to_owned());
            args.push(familiar.identity_preamble());
            prompt.to_owned()
        }
        (Some(familiar), None) => format!("{}\n\n{prompt}", familiar.identity_preamble()),
        (None, _) => prompt.to_owned(),
    };
    // The prompt is user data, so it always rides behind the terminator.
    args.push("--".to_owned());
    args.push(prompt);
    let args = sanitize_argv_for_program(
        harness_id,
        HarnessLaunchMode::NonInteractive,
        &program,
        args,
    );
    Ok((program, args))
}

/// Environment-free core of command construction. The three env-dependent
/// inputs — the resolved spec set, the Claude permission-bypass decision, and
/// executable resolution — are supplied by the caller, so the argv logic
/// itself never consults process env and tests can inject all three.
#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub fn command_parts_with_specs(
    specs: &[HarnessCommandSpec],
    harness_id: &str,
    prompt: &str,
    mode: HarnessLaunchMode,
    hint: Option<&ConversationHint>,
    familiar: Option<&FamiliarContext>,
    options: HarnessLaunchOptions<'_>,
    codex_json: bool,
    claude_bypass_enabled: bool,
    resolve_program: impl Fn(&str) -> String,
) -> Result<(String, Vec<String>)> {
    let configured_ids = specs
        .iter()
        .map(|spec| spec.id.as_str())
        .collect::<Vec<_>>();
    let spec = specs
        .iter()
        .find(|spec| spec.id == harness_id)
        .cloned()
        .ok_or_else(|| anyhow!(unsupported_harness_message(harness_id, &configured_ids)))?;
    let program = resolve_program(&spec.executable);
    let scoped_write = matches!(
        options.launch_policy,
        Some(LaunchPolicy::ClaudeScopedWrite(_))
    );
    anyhow::ensure!(
        !scoped_write || (spec.id == "claude" && spec.source == "bundled"),
        "writeScope requires the bundled Claude adapter"
    );
    anyhow::ensure!(
        !matches!(options.launch_policy, Some(LaunchPolicy::ReadOnlyScope))
            || (spec.id == "claude" && spec.source == "bundled"),
        "a read-only main session requires the bundled Claude adapter"
    );
    if matches!(
        options.launch_policy,
        Some(LaunchPolicy::AntigravityEditTurn)
    ) {
        anyhow::ensure!(
            spec.id == "agy"
                && spec.stream_protocol == StreamProtocol::AgyStreamJson
                && hint.is_none()
                && familiar.is_none(),
            "An edit turn requires a fresh Antigravity stream"
        );
    }
    let enforced_permission = match options.launch_policy {
        Some(LaunchPolicy::EnforcedPermission(permission)) => Some(*permission),
        Some(LaunchPolicy::ReadOnlyScope) => Some(Permission::ReadOnly),
        _ => None,
    };
    // An enforced permission is the only permission flag the harness may
    // receive: the environment's bypass opt-in must not add another.
    let claude_bypass_enabled =
        claude_bypass_enabled && !scoped_write && enforced_permission.is_none();

    // Model selection forwards to the harness's native flag as a normal option
    // ahead of the prompt positional. Adapters that declare no model mechanism
    // yield no args (the run layer warns); a blank/missing model is a no-op.
    let model_args: Vec<String> = match options.normalized_model() {
        Some(m) if !m.is_empty() => spec.model_args(m)?,
        _ => Vec::new(),
    };
    // Sandbox/permission policy forwards to the harness's native flag ahead of
    // the prompt positional, mirroring model selection. Harnesses that declare
    // no sandbox mechanism yield no args (the run layer warns); `None` leaves
    // the harness at its default (equivalent to `Full`).
    let sandbox_args: Vec<String> = match (enforced_permission, options.permission) {
        (Some(permission), requested) => {
            anyhow::ensure!(
                requested.is_none() && options.add_dirs.is_empty(),
                "an enforced permission cannot be combined with separate permission or add-dir options"
            );
            let args = spec.sandbox_args(permission);
            anyhow::ensure!(
                !args.is_empty(),
                "harness `{}` declares no way to enforce permission `{}`",
                spec.id,
                permission.as_str()
            );
            args
        }
        (None, Some(p)) => spec.sandbox_args(p),
        (None, None) => Vec::new(),
    };
    // Additional trusted directories forward as repeated native add-dir flags
    // ahead of the prompt positional, mirroring model selection. Harnesses
    // that declare no add-dir mechanism yield no args (the run layer warns).
    let add_dir_args: Vec<String> = spec.add_dir_args(options.add_dirs);
    let launch_policy_args = launch_policy_args(harness_id, mode, options)?;
    let mut launch_option_args = launch_option_args(&spec, options);
    if let Some(limit) = options.max_turns {
        let declared = spec
            .run_budget()
            .context("Adapter does not support explicit model-round budgets")?;
        anyhow::ensure!(limit > 0, "Model-round budget must be positive and finite");
        launch_option_args.extend([declared.flag.to_owned(), limit.to_string()]);
    }

    // Resolve effective prompt: inject familiar identity preamble when present.
    // Harnesses with a dedicated --system-prompt flag get identity there instead,
    // keeping the task prompt clean.
    let has_system_prompt_flag = spec.system_prompt_flag.is_some();
    let effective_prompt = match familiar {
        Some(f) if !has_system_prompt_flag => {
            format!("{preamble}\n\n{prompt}", preamble = f.identity_preamble())
        }
        _ => prompt.to_string(),
    };

    // Stream mode reads prompts from stdin as JSON messages, so the prompt
    // argument is not appended. The continuity hint (claude resume / init)
    // still maps to a CLI flag; codex falls back to one-shot.
    if mode == HarnessLaunchMode::Stream {
        if let Some(mut args) = stream_args(&spec, hint) {
            // Claude stream mode: inject identity via --system-prompt flag.
            if let (Some(flag), Some(f)) = (spec.system_prompt_flag.as_deref(), familiar) {
                args.insert(0, f.identity_preamble());
                args.insert(0, flag.to_string());
            }
            return Ok((
                program.clone(),
                with_claude_permission_flags_enabled(
                    harness_id,
                    sanitize_argv_for_program(
                        harness_id,
                        mode,
                        &program,
                        prepend_launch_args(
                            &model_args,
                            &sandbox_args,
                            &add_dir_args,
                            &launch_policy_args,
                            &launch_option_args,
                            args,
                        ),
                    ),
                    claude_bypass_enabled,
                ),
            ));
        }
        // Harness doesn't support stream: fall through to non-interactive.
        let mut args = spec.prompt_args(&effective_prompt, HarnessLaunchMode::NonInteractive);
        if codex_json {
            add_codex_exec_json_flag(&spec, &mut args)?;
        }
        return Ok((
            program.clone(),
            with_claude_permission_flags_enabled(
                harness_id,
                sanitize_argv_for_program(
                    harness_id,
                    mode,
                    &program,
                    prepend_launch_args(
                        &model_args,
                        &sandbox_args,
                        &add_dir_args,
                        &launch_policy_args,
                        &launch_option_args,
                        args,
                    ),
                ),
                claude_bypass_enabled,
            ),
        ));
    }

    if let Some(hint) = hint {
        if let Some(mut args) = continuity_args(&spec, mode, hint) {
            if codex_json {
                add_codex_exec_json_flag(&spec, &mut args)?;
            }
            // Inject identity via --system-prompt for harnesses that support it.
            if let (Some(flag), Some(f)) = (spec.system_prompt_flag.as_deref(), familiar) {
                args.insert(0, f.identity_preamble());
                args.insert(0, flag.to_string());
            }
            let args = sanitize_argv_for_program(
                harness_id,
                mode,
                &program,
                prepend_launch_args(
                    &model_args,
                    &sandbox_args,
                    &add_dir_args,
                    &launch_policy_args,
                    &launch_option_args,
                    // The prompt rides behind the harness's prompt flag when it
                    // declares one (continuity launches are always
                    // non-interactive, so the shared `prompt_flag` applies), or
                    // behind `--` for positional-prompt harnesses — user data
                    // must not parse as harness flags either way.
                    args.into_iter()
                        .chain(match spec.prompt_flag.as_deref() {
                            Some(flag) => vec![format!("{flag}={effective_prompt}")],
                            None => vec!["--".to_string(), effective_prompt],
                        })
                        .collect(),
                ),
            );
            return Ok((
                program,
                with_claude_permission_flags_enabled(harness_id, args, claude_bypass_enabled),
            ));
        }
    }

    let mut args = spec.prompt_args(&effective_prompt, mode);
    if codex_json {
        add_codex_exec_json_flag(&spec, &mut args)?;
    }
    // Inject identity via --system-prompt for harnesses that support it,
    // prepending before the prompt args.
    if let (Some(flag), Some(f)) = (spec.system_prompt_flag.as_deref(), familiar) {
        args.insert(0, f.identity_preamble());
        args.insert(0, flag.to_string());
    }
    Ok((
        program.clone(),
        with_claude_permission_flags_enabled(
            harness_id,
            sanitize_argv_for_program(
                harness_id,
                mode,
                &program,
                prepend_launch_args(
                    &model_args,
                    &sandbox_args,
                    &add_dir_args,
                    &launch_policy_args,
                    &launch_option_args,
                    args,
                ),
            ),
            claude_bypass_enabled,
        ),
    ))
}

/// Add `--json` directly after Codex's declared `exec` subcommand while the
/// argument vector still consists only of harness-owned prefix args plus the
/// final prompt. Launch options are prepended later, and the prompt is behind
/// `--`, so neither can affect this structural insertion point.
#[doc(hidden)]
pub fn add_codex_exec_json_flag(spec: &HarnessCommandSpec, args: &mut Vec<String>) -> Result<()> {
    let exec_index = spec
        .non_interactive_prompt_prefix_args
        .iter()
        .position(|arg| arg == "exec")
        .context("Codex adapter must declare an `exec` non-interactive subcommand")?;
    if args.get(exec_index).map(String::as_str) != Some("exec") {
        anyhow::bail!(
            "Codex adapter's constructed command no longer contains `exec` at its declared position"
        );
    }
    args.insert(exec_index + 1, "--json".to_string());
    Ok(())
}

/// Antigravity models whose effort cannot be combined with `--effort`:
/// Orchestrator models reject `--effort` outright, and suffixed slugs such as
/// `gemini-4-neon-xhigh` or `gemini-4-hydrogen-low` reject any conflicting
/// `--effort` with exit status 1.
fn agy_model_fixes_effort(model: &str) -> bool {
    let bare = normalize_model_id(model);
    bare.starts_with("gemini-pro-orchestrator")
        || ["-low", "-medium", "-high", "-xhigh", "-max"]
            .iter()
            .any(|suffix| bare.ends_with(suffix))
}

/// `--think` and `--speed` as the harness's declared effort flag. A harness
/// that declares none (codex) gets no argument; the run layer warns.
#[doc(hidden)]
pub fn launch_option_args(
    spec: &HarnessCommandSpec,
    options: HarnessLaunchOptions<'_>,
) -> Vec<String> {
    let Some(flag) = spec.effort_flag.as_deref() else {
        return Vec::new();
    };
    if spec.id == "agy" && options.model.is_some_and(agy_model_fixes_effort) {
        return Vec::new();
    }
    options
        .claude_effort()
        .map(|effort| vec![flag.to_string(), effort.to_string()])
        .unwrap_or_default()
}

#[doc(hidden)]
pub fn launch_policy_args(
    harness_id: &str,
    mode: HarnessLaunchMode,
    options: HarnessLaunchOptions<'_>,
) -> Result<Vec<String>> {
    let Some(policy) = options.launch_policy else {
        return Ok(Vec::new());
    };
    if let LaunchPolicy::AntigravityEditTurn = policy {
        anyhow::ensure!(
            harness_id == "agy"
                && mode == HarnessLaunchMode::Stream
                && options.permission.is_none()
                && options.add_dirs.is_empty(),
            "Antigravity edits require an isolated stream policy"
        );
        return Ok(vec![
            "--mode".into(),
            "accept-edits".into(),
            r#"--settings={"permissions":{"deny":["command(*)"]}}"#.into(),
        ]);
    }
    if let LaunchPolicy::EnforcedPermission(_) = policy {
        // Its arguments are the harness's own sandbox arguments, built with
        // the adapter spec in `command_parts_with_specs`.
        return Ok(Vec::new());
    }
    if let LaunchPolicy::ReadOnlyScope = policy {
        anyhow::ensure!(
            harness_id == "claude" && mode == HarnessLaunchMode::Stream,
            "a read-only main session is supported only for Claude streamed launches"
        );
        // Plan mode comes from the adapter's sandbox arguments and the deny
        // rules from `claude_policy`. A deny list misses tools that do not
        // exist yet, so the tool list itself is closed here.
        return Ok(vec![
            "--tools".into(),
            READ_ONLY_SCOPE_TOOLS.into(),
            "--strict-mcp-config".into(),
        ]);
    }
    if let LaunchPolicy::ClaudeScopedWrite(scope) = policy {
        anyhow::ensure!(
            harness_id == "claude" && mode == HarnessLaunchMode::Stream,
            "writeScope is supported only for Claude streamed launches"
        );
        anyhow::ensure!(
            options.permission.is_none() && options.add_dirs.is_empty(),
            "writeScope cannot be combined with permission or add-dir options"
        );
        return scope.native_args_with(options.fast_mode);
    }
    let LaunchPolicy::UnattendedWorkspaceWrite { add_dirs } = policy else {
        unreachable!()
    };
    if harness_id != "codex" || mode != HarnessLaunchMode::NonInteractive {
        anyhow::bail!("launchPolicy is supported only for Codex nonInteractive launches");
    }
    if options.permission.is_some() || !options.add_dirs.is_empty() {
        anyhow::bail!(
            "launchPolicy cannot be combined with separate permission or add-dir options"
        );
    }

    // Keep the public flag for Codex versions that honor it directly, but also
    // pin the config value as a highest-precedence session override. Codex
    // 0.146.1 parses the root `--ask-for-approval` flag without inheriting it
    // into `exec`; its headless default can then be discarded when AutoReview
    // is configured, allowing an untrusted project to select `untrusted`.
    // The explicit config override survives that AutoReview rebuild.
    let mut args = vec![
        "--ask-for-approval".to_string(),
        "never".to_string(),
        "-c".to_string(),
        r#"approval_policy="never""#.to_string(),
        "--sandbox".to_string(),
        "workspace-write".to_string(),
    ];
    // Codex 0.146.1 safely downgrades `workspace-write` to `read-only` on
    // native Windows unless a supported Windows sandbox backend is selected.
    // The unelevated restricted-token backend is the least-privileged backend
    // that enforces workspace-write there. Keep this explicit override inside
    // the already Windows/Codex/noninteractive-only launchPolicy boundary;
    // Codex reports backend setup failures through the preserved stderr/exit
    // path instead of silently running without a sandbox.
    if cfg!(windows) {
        args.push("-c".to_string());
        args.push(r#"windows.sandbox="unelevated""#.to_string());
    }
    for dir in add_dirs {
        args.push("--add-dir".to_string());
        args.push(dir.clone());
    }
    Ok(args)
}

/// Prepend resolved launch argv tokens ahead of `args` (which ends with the
/// prompt positional). Keeps Coven-managed options before the prompt, matching
/// how Cave emits run flags.
#[doc(hidden)]
pub fn prepend_launch_args(
    model_args: &[String],
    sandbox_args: &[String],
    add_dir_args: &[String],
    policy_args: &[String],
    option_args: &[String],
    args: Vec<String>,
) -> Vec<String> {
    if model_args.is_empty()
        && sandbox_args.is_empty()
        && add_dir_args.is_empty()
        && policy_args.is_empty()
        && option_args.is_empty()
    {
        return args;
    }
    let mut out = Vec::with_capacity(
        model_args.len()
            + sandbox_args.len()
            + add_dir_args.len()
            + policy_args.len()
            + option_args.len()
            + args.len(),
    );
    out.extend_from_slice(model_args);
    out.extend_from_slice(sandbox_args);
    out.extend_from_slice(add_dir_args);
    out.extend_from_slice(policy_args);
    out.extend_from_slice(option_args);
    out.extend(args);
    out
}

/// Per-harness translation of stream-mode launch into CLI args. Stream-mode
/// processes are long-lived: stdin is a stream of newline-delimited JSON
/// messages and stdout is a stream of newline-delimited JSON events.
/// Returns `None` for harnesses that don't support stream mode so the
/// caller can fall back to a one-shot launch.
/// Preserve the established quoting contract only where a Windows batch shim
/// actually causes argv to cross a second cmd.exe parse. Native executables
/// always receive exact values. Security-sensitive noninteractive Codex npm
/// shims also keep exact argv here because the command builder subsequently
/// resolves them to their validated native executable before spawn. Interactive
/// and stream Codex retain their existing shim/PTY behavior.
#[cfg(windows)]
#[doc(hidden)]
pub fn sanitize_argv_for_program(
    harness_id: &str,
    mode: HarnessLaunchMode,
    program: &str,
    args: Vec<String>,
) -> Vec<String> {
    let is_batch = Path::new(program)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
        });
    if !is_batch || (harness_id == "codex" && mode == HarnessLaunchMode::NonInteractive) {
        return args;
    }
    args.into_iter()
        .map(|arg| escape_cmd_shim_metacharacters(&arg))
        .collect()
}

#[cfg(not(windows))]
#[doc(hidden)]
pub fn sanitize_argv_for_program(
    _harness_id: &str,
    _mode: HarnessLaunchMode,
    _program: &str,
    args: Vec<String>,
) -> Vec<String> {
    args
}

#[cfg(windows)]
#[doc(hidden)]
pub fn escape_cmd_shim_metacharacters(arg: &str) -> String {
    const CMD_METACHARACTERS: &[char] = &['&', '|', '<', '>', '^', '%', '!', '"'];
    if !arg
        .chars()
        .any(|character| CMD_METACHARACTERS.contains(&character))
    {
        return arg.to_string();
    }

    let mut escaped = String::with_capacity((arg.len() * 2) + 2);
    escaped.push('"');
    for character in arg.chars() {
        if CMD_METACHARACTERS.contains(&character) {
            escaped.push('^');
        }
        escaped.push(character);
    }
    escaped.push('"');
    escaped
}

/// Stream-json launch args for a harness, from its declared `stream_args`.
/// Returns `None` when the harness doesn't declare a stream-json mode so the
/// caller falls back to non-interactive. The conversation hint maps to the
/// declared session pre-assign/resume flags; a harness that declares no
/// `session_id_flag` (auto-generated ids) or no `resume_flag` simply launches
/// without the corresponding flag and the chat layer captures the id from the
/// first turn's output instead.
#[doc(hidden)]
pub fn stream_args(
    spec: &HarnessCommandSpec,
    hint: Option<&ConversationHint>,
) -> Option<Vec<String>> {
    if !spec.capabilities.stream {
        return None;
    }
    let declared = spec.stream_args.as_ref()?;
    let mut args: Vec<String> = declared.prefix_args.clone();
    if let Some(hint) = hint {
        let flag = match hint {
            ConversationHint::Init { .. } => declared.session_id_flag.as_deref(),
            ConversationHint::Resume { .. } => declared.resume_flag.as_deref(),
        };
        if let Some(flag) = flag {
            args.push(flag.to_string());
            args.push(hint.id().to_string());
        }
    }
    Some(args)
}

/// Per-harness translation of a `ConversationHint` into CLI args that precede
/// the prompt. Returns `None` when the harness has no resume support (or when
/// the launch mode doesn't support it) so the caller falls back to defaults.
#[doc(hidden)]
pub fn continuity_args(
    spec: &HarnessCommandSpec,
    mode: HarnessLaunchMode,
    hint: &ConversationHint,
) -> Option<Vec<String>> {
    // Continuity only makes sense in non-interactive mode today. Interactive
    // mode launches the harness TUI, which has its own resume picker.
    if mode != HarnessLaunchMode::NonInteractive {
        return None;
    }
    let declared = spec.continuity_args.as_ref()?;
    match hint {
        ConversationHint::Init { .. } => {
            let flag = declared.session_id_flag()?;
            let mut args = declared.init_prefix_args.clone();
            args.push(flag.to_string());
            args.push(hint.id().to_string());
            Some(args)
        }
        ConversationHint::Resume { .. } => {
            if !declared.has_resume_launch() {
                return None;
            }
            let mut args = declared.resume_prefix_args.clone();
            if let Some(flag) = declared.resume_flag() {
                args.push(flag.to_string());
            }
            args.push(hint.id().to_string());
            Some(args)
        }
    }
}

#[doc(hidden)]
pub fn executable_exists(executable: &str) -> bool {
    env::var_os("PATH")
        .map(|paths| executable_exists_in_paths(executable, env::split_paths(&paths)))
        .unwrap_or(false)
}

/// Availability check for a harness: most harnesses rely on PATH only, but
/// `coven-code` is also available when the managed engine resolver finds it
/// (e.g. `~/.coven/engine/<ver>/coven-code` not on PATH).
#[doc(hidden)]
pub fn harness_available(executable: &str) -> bool {
    harness_available_with(executable, || crate::engine::resolve().is_some())
}

/// `engine_resolves` is injected so tests can drive the managed-engine branch
/// without touching process env (COVEN_ENGINE_BIN / PATH / HOME).
#[doc(hidden)]
pub fn harness_available_with(executable: &str, engine_resolves: impl FnOnce() -> bool) -> bool {
    if executable == crate::engine::ENGINE_HARNESS_ID {
        // The engine resolver already checks PATH (and the legacy dir); the
        // extra executable_exists is a cheap safety valve for the rare case
        // where PATH changed between here and an eventual spawn.
        return engine_resolves() || executable_exists(executable);
    }
    executable_exists(executable)
}

#[cfg(windows)]
#[doc(hidden)]
pub fn spawn_executable_for_platform(executable: &str) -> String {
    // For the managed engine, return the absolute path directly so a coven-code
    // binary that isn't on PATH can still be spawned correctly.
    if executable == crate::engine::ENGINE_HARNESS_ID {
        if let Some(r) = crate::engine::resolve() {
            return r.path.to_string_lossy().into_owned();
        }
    }
    env::var_os("PATH")
        .and_then(|paths| {
            resolve_executable_in_paths_for_windows(
                executable,
                env::split_paths(&paths),
                pathext_extensions(),
            )
        })
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| executable.to_string())
}

#[cfg(not(windows))]
#[doc(hidden)]
pub fn spawn_executable_for_platform(executable: &str) -> String {
    // For the managed engine, return the absolute path directly so a coven-code
    // binary that isn't on PATH can still be spawned correctly.
    if executable == crate::engine::ENGINE_HARNESS_ID {
        if let Some(r) = crate::engine::resolve() {
            return r.path.to_string_lossy().into_owned();
        }
    }
    executable.to_string()
}

#[doc(hidden)]
pub fn executable_exists_in_paths<I>(executable: &str, paths: I) -> bool
where
    I: IntoIterator<Item = PathBuf>,
{
    if executable.contains('/') || executable.contains('\\') {
        return false;
    }

    paths.into_iter().any(|path| {
        executable_candidates(&path, executable)
            .any(|candidate| crate::install_conflict::is_runnable(&candidate))
    })
}

#[doc(hidden)]
pub fn resolve_executable_in_paths_for_windows<I>(
    executable: &str,
    paths: I,
    extensions: Vec<String>,
) -> Option<PathBuf>
where
    I: IntoIterator<Item = PathBuf>,
{
    if executable.contains('/') || executable.contains('\\') {
        return None;
    }

    let paths: Vec<PathBuf> = paths.into_iter().collect();
    if Path::new(executable).extension().is_some() {
        return paths
            .into_iter()
            .map(|path| path.join(executable))
            .find(|candidate| candidate.is_file());
    }

    // Honor PATHEXT precedence globally. Cave intentionally prepends npm's
    // shim directory to PATH, but Windows prefers a real .EXE over a later
    // .CMD entry when PATHEXT lists .EXE first. Searching every extension per
    // directory inverted that rule and selected codex.cmd, which cannot carry
    // Cave's large multiline prompt safely through cmd.exe.
    extensions.into_iter().find_map(|extension| {
        let normalized = if extension.starts_with('.') {
            extension
        } else {
            format!(".{extension}")
        };
        paths
            .iter()
            .map(|path| path.join(format!("{executable}{normalized}")))
            .find(|candidate| candidate.is_file())
    })
}

#[cfg(windows)]
#[doc(hidden)]
pub fn executable_candidates<'a>(
    path: &'a Path,
    executable: &'a str,
) -> impl Iterator<Item = PathBuf> + 'a {
    windows_executable_candidates(path, executable, pathext_extensions()).into_iter()
}

#[cfg(windows)]
#[doc(hidden)]
pub fn pathext_extensions() -> Vec<String> {
    env::var_os("PATHEXT")
        .map(|value| {
            env::split_paths(&value)
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| vec![".COM".into(), ".EXE".into(), ".BAT".into(), ".CMD".into()])
}

#[cfg(windows)]
#[doc(hidden)]
pub fn windows_executable_candidates(
    path: &Path,
    executable: &str,
    extensions: Vec<String>,
) -> Vec<PathBuf> {
    let base = path.join(executable);
    let has_extension = Path::new(executable).extension().is_some();
    if has_extension {
        return vec![base];
    }
    extensions
        .into_iter()
        .map(move |extension| {
            let normalized = if extension.starts_with('.') {
                extension
            } else {
                format!(".{extension}")
            };
            path.join(format!("{executable}{normalized}"))
        })
        .collect()
}

#[cfg(not(windows))]
#[doc(hidden)]
pub fn executable_candidates<'a>(
    path: &'a Path,
    executable: &'a str,
) -> impl Iterator<Item = PathBuf> + 'a {
    std::iter::once(path.join(executable))
}
