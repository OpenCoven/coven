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
const SHADOWED_BUILTIN_MANIFEST_SUFFIX: &str = ".shadowed-by-builtin";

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
pub(crate) struct ChatHarnessSummary {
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
    /// Fresh Antigravity stream. The daemon closes stdin after the approved prompt.
    AntigravityEditTurn,
}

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

    fn claude_effort(self) -> &'static str {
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
    fn normalized_model(self) -> Option<&'a str> {
        self.model.map(str::trim).filter(|m| !m.is_empty())
    }

    /// The permission this launch runs under: the enforced policy when there
    /// is one, otherwise the requested option.
    pub(crate) fn effective_permission(self) -> Option<Permission> {
        match self.launch_policy {
            Some(LaunchPolicy::EnforcedPermission(permission)) => Some(*permission),
            _ => self.permission,
        }
    }

    pub(crate) fn claude_effort(self) -> Option<&'static str> {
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
fn declared_capabilities(harness_id: &str) -> Capabilities {
    declared_capabilities_in(
        &configured_harness_specs().unwrap_or_else(|_| built_in_harness_specs()),
        harness_id,
    )
}

fn declared_capabilities_in(specs: &[HarnessCommandSpec], harness_id: &str) -> Capabilities {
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

fn declared_stream_protocol_in(specs: &[HarnessCommandSpec], harness_id: &str) -> StreamProtocol {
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

fn stream_prompt_args_in(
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

fn models_command_in(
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
fn spec_supports_chat_resume(spec: &HarnessCommandSpec) -> bool {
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

// The sandbox/permission mapping is the shared `coven_runtime_spec::SandboxMapping`:
// either a single `--flag value` pair per policy (codex, claude) or a whole
// argv list per policy for harnesses whose permission surface is
// boolean/multi-token flags (e.g. GitHub Copilot CLI's `--allow-all` /
// `--deny-tool …`).
impl Permission {
    /// The shared-spec equivalent, for driving `SandboxMapping::args`.
    fn to_spec(self) -> coven_runtime_spec::Permission {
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
    fn session_id_flag(&self) -> Option<&str> {
        self.session_id_flag
            .as_deref()
            .map(str::trim)
            .filter(|flag| !flag.is_empty())
    }

    fn resume_flag(&self) -> Option<&str> {
        self.resume_flag
            .as_deref()
            .map(str::trim)
            .filter(|flag| !flag.is_empty())
    }

    fn has_init_launch(&self) -> bool {
        self.session_id_flag().is_some()
            || self
                .init_prefix_args
                .iter()
                .any(|arg| !arg.trim().is_empty())
    }

    fn has_resume_launch(&self) -> bool {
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
pub(crate) fn is_safe_model_arg(model: &str) -> bool {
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
fn expand_model_template(template: &str, model: &str) -> Vec<String> {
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
    fn from_spec(spec: HarnessCommandSpec) -> Self {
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
    fn from_spec(spec: HarnessCommandSpec) -> Self {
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
struct AdapterEnv {
    /// Resolved Coven home (root of the trusted `adapters/` directory).
    coven_home: Option<PathBuf>,
    /// Value of [`EXTERNAL_ADAPTER_MANIFEST_ENV`].
    manifest_path: Option<std::ffi::OsString>,
    /// Value of [`EXTERNAL_ADAPTER_DIRS_ENV`].
    adapter_dirs: Option<std::ffi::OsString>,
}

impl AdapterEnv {
    fn from_process() -> Self {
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

fn configured_harness_specs_from(adapter_env: &AdapterEnv) -> Result<Vec<HarnessCommandSpec>> {
    let mut specs = built_in_harness_specs();
    specs.extend(external_harness_specs(adapter_env)?);
    Ok(specs)
}

pub fn configured_harnesses() -> Result<Vec<HarnessSummary>> {
    configured_harnesses_from(&AdapterEnv::from_process())
}

fn configured_harnesses_from(adapter_env: &AdapterEnv) -> Result<Vec<HarnessSummary>> {
    Ok(configured_harness_specs_from(adapter_env)?
        .into_iter()
        .map(HarnessSummary::from_spec)
        .collect())
}

pub(crate) fn configured_chat_harnesses() -> Result<Vec<ChatHarnessSummary>> {
    configured_chat_harnesses_from(&AdapterEnv::from_process())
}

fn configured_chat_harnesses_from(adapter_env: &AdapterEnv) -> Result<Vec<ChatHarnessSummary>> {
    Ok(configured_harness_specs_from(adapter_env)?
        .into_iter()
        .map(ChatHarnessSummary::from_spec)
        .collect())
}

pub(crate) fn built_in_chat_harnesses() -> Vec<ChatHarnessSummary> {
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

fn external_harness_specs(adapter_env: &AdapterEnv) -> Result<Vec<HarnessCommandSpec>> {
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
enum AdapterManifestSource {
    Path(PathBuf),
    TrustedRecipe {
        path: PathBuf,
        manifest: &'static str,
    },
}

impl AdapterManifestSource {
    fn path(&self) -> &Path {
        match self {
            Self::Path(path) | Self::TrustedRecipe { path, .. } => path,
        }
    }

    fn load_specs(&self, built_ins: &[HarnessCommandSpec]) -> Result<Vec<HarnessCommandSpec>> {
        match self {
            Self::Path(path) => load_external_harness_specs(path, built_ins),
            Self::TrustedRecipe { path, manifest } => {
                parse_external_harness_specs(manifest, path, built_ins)
            }
        }
    }
}

fn external_adapter_manifest_sources(adapter_env: &AdapterEnv) -> Vec<AdapterManifestSource> {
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

fn explicit_adapter_manifest_source(path: PathBuf) -> AdapterManifestSource {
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

fn trusted_adapter_manifest_sources(coven_home: &Path) -> Vec<AdapterManifestSource> {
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

fn coven_home_from_process_env() -> Option<PathBuf> {
    crate::paths::coven_home_dir().ok()
}

fn adapter_manifest_paths_in_dir(dir: &Path) -> Vec<PathBuf> {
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

fn legacy_adapter_manifests(adapter_id: &str) -> &'static [&'static str] {
    // PR #465 established the safe compatibility boundary for Hermes: accept
    // only exact previously trusted bytes, then execute the current recipe in
    // memory. Apply that same migration rule to every updated trusted recipe.
    match adapter_id {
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

fn trusted_adapter_manifest_size_is_candidate(adapter_id: &str, size: u64) -> bool {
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
const AGY_ADAPTER_MANIFEST: &str = r#"{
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
const GROK_BUILD_ADAPTER_MANIFEST: &str = r#"{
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

const LEGACY_GROK_BUILD_ADAPTER_MANIFEST: &str = r#"{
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

const HERMES_ADAPTER_MANIFEST: &str = r#"{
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

const LEGACY_HERMES_ADAPTER_MANIFEST: &str = r#"{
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
const CAVE_HERMES_POSIX_1_0_2_MANIFEST: &str = r#"{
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

const CAVE_HERMES_WINDOWS_1_0_2_MANIFEST: &str = r#"{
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
const OPENCODE_ADAPTER_MANIFEST: &str = r#"{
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

const LEGACY_OPENCODE_ADAPTER_MANIFEST: &str = r#"{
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
const INTERPRETER_EXECUTABLES: &[&str] = &[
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
const PROMPT_EVALUATING_FLAGS: &[&str] = &["-c", "-e", "--eval", "--command", "-command", "/c"];

fn is_interpreter_executable(executable: &str) -> bool {
    let lowered = executable.trim().to_ascii_lowercase();
    let stem = lowered.strip_suffix(".exe").unwrap_or(lowered.as_str());
    INTERPRETER_EXECUTABLES.contains(&stem)
}

fn prompt_evaluating_flag(args: &[String]) -> Option<&String> {
    args.iter().find(|arg| {
        let trimmed = arg.trim();
        PROMPT_EVALUATING_FLAGS
            .iter()
            .any(|flag| trimmed.eq_ignore_ascii_case(flag))
    })
}

fn load_external_harness_specs(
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

fn parse_external_harness_specs(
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
struct ExternalHarnessAdapterRegistry {
    #[serde(default)]
    adapters: Vec<ExternalHarnessAdapterSpec>,
}

#[derive(Debug, Deserialize)]
struct ExternalHarnessAdapterSpec {
    id: String,
    label: String,
    executable: String,
    #[serde(alias = "interactivePromptPrefixArgs")]
    interactive_prompt_prefix_args: Vec<String>,
    #[serde(alias = "nonInteractivePromptPrefixArgs")]
    non_interactive_prompt_prefix_args: Vec<String>,
    install_hint: String,
    #[serde(default, alias = "systemPromptFlag")]
    system_prompt_flag: Option<String>,
    #[serde(default, alias = "promptFlag")]
    prompt_flag: Option<String>,
    #[serde(default, alias = "interactivePromptFlag")]
    interactive_prompt_flag: Option<String>,
    /// How this adapter takes a model selection. Declare `model_flag` for a
    /// simple `--flag <value>` pair, or `model_arg_template` for anything else
    /// (e.g. `"-c model={model}"`). Omit both and `coven run --model` is a
    /// warned no-op for this adapter rather than an error.
    #[serde(default, alias = "modelFlag")]
    model_flag: Option<String>,
    #[serde(default, alias = "modelArgTemplate")]
    model_arg_template: Option<String>,
    /// How provider-qualified model ids are forwarded. Omission preserves the
    /// legacy strip-provider behavior.
    #[serde(default, alias = "modelIdTransform")]
    model_id_transform: ModelIdTransform,
    /// Behavioral capabilities. Omitted fields default to the conservative
    /// baseline (all off), so legacy adapters deserialize unchanged.
    #[serde(default)]
    capabilities: Capabilities,
    /// Native sandbox/permission mapping (single-flag or argv-list form).
    /// Omit and `coven run --permission` stays a warned no-op.
    #[serde(default)]
    sandbox: Option<SandboxMapping>,
    /// CLI flag that trusts an additional directory (repeated per dir).
    /// Omit and `coven run --add-dir` stays a warned no-op.
    #[serde(default, alias = "addDirFlag")]
    add_dir_flag: Option<String>,
    /// Stream-json launch args. Required when `capabilities.stream`.
    #[serde(default, alias = "streamArgs")]
    stream_args: Option<StreamArgs>,
    /// One-shot non-interactive continuity args.
    #[serde(default, alias = "continuityArgs")]
    continuity_args: Option<ContinuityArgs>,
    /// Stream-mode wire format. Omit for Claude-shaped `stream-json`.
    #[serde(default, alias = "streamProtocol")]
    stream_protocol: StreamProtocol,
    /// CLI flag that takes a reasoning-effort level. Requires
    /// `capabilities.think` or `capabilities.speed`.
    #[serde(default, alias = "effortFlag")]
    effort_flag: Option<String>,
    /// Arguments that make the executable list its available models.
    #[serde(default, alias = "modelsCommand")]
    models_command: Option<Vec<String>>,
}

impl ExternalHarnessAdapterSpec {
    fn into_spec(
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

fn valid_adapter_id(value: &str) -> bool {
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
#[cfg(test)]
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

fn claude_permission_bypass_enabled_from_value(value: Option<&str>) -> bool {
    value
        .map(|value| {
            let value = value.trim();
            value == "1" || value.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

fn with_claude_permission_flags_enabled(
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
fn command_parts_for_harness_with_conversation_inner(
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
fn envelope_command_parts_with_specs(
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
fn command_parts_with_specs(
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
fn add_codex_exec_json_flag(spec: &HarnessCommandSpec, args: &mut Vec<String>) -> Result<()> {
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

/// `--think` and `--speed` as the harness's declared effort flag. A harness
/// that declares none (codex) gets no argument; the run layer warns.
fn launch_option_args(spec: &HarnessCommandSpec, options: HarnessLaunchOptions<'_>) -> Vec<String> {
    let Some(flag) = spec.effort_flag.as_deref() else {
        return Vec::new();
    };
    options
        .claude_effort()
        .map(|effort| vec![flag.to_string(), effort.to_string()])
        .unwrap_or_default()
}

fn launch_policy_args(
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
    if let LaunchPolicy::ClaudeScopedWrite(scope) = policy {
        anyhow::ensure!(
            harness_id == "claude" && mode == HarnessLaunchMode::Stream,
            "writeScope is supported only for Claude streamed launches"
        );
        anyhow::ensure!(
            options.permission.is_none() && options.add_dirs.is_empty(),
            "writeScope cannot be combined with permission or add-dir options"
        );
        return scope.native_args();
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
fn prepend_launch_args(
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
pub(crate) fn sanitize_argv_for_program(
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
pub(crate) fn sanitize_argv_for_program(
    _harness_id: &str,
    _mode: HarnessLaunchMode,
    _program: &str,
    args: Vec<String>,
) -> Vec<String> {
    args
}

#[cfg(windows)]
fn escape_cmd_shim_metacharacters(arg: &str) -> String {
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
fn stream_args(spec: &HarnessCommandSpec, hint: Option<&ConversationHint>) -> Option<Vec<String>> {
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
fn continuity_args(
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

fn executable_exists(executable: &str) -> bool {
    env::var_os("PATH")
        .map(|paths| executable_exists_in_paths(executable, env::split_paths(&paths)))
        .unwrap_or(false)
}

/// Availability check for a harness: most harnesses rely on PATH only, but
/// `coven-code` is also available when the managed engine resolver finds it
/// (e.g. `~/.coven/engine/<ver>/coven-code` not on PATH).
pub(crate) fn harness_available(executable: &str) -> bool {
    harness_available_with(executable, || crate::engine::resolve().is_some())
}

/// `engine_resolves` is injected so tests can drive the managed-engine branch
/// without touching process env (COVEN_ENGINE_BIN / PATH / HOME).
fn harness_available_with(executable: &str, engine_resolves: impl FnOnce() -> bool) -> bool {
    if executable == crate::engine::ENGINE_HARNESS_ID {
        // The engine resolver already checks PATH (and the legacy dir); the
        // extra executable_exists is a cheap safety valve for the rare case
        // where PATH changed between here and an eventual spawn.
        return engine_resolves() || executable_exists(executable);
    }
    executable_exists(executable)
}

#[cfg(windows)]
pub(crate) fn spawn_executable_for_platform(executable: &str) -> String {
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
pub(crate) fn spawn_executable_for_platform(executable: &str) -> String {
    // For the managed engine, return the absolute path directly so a coven-code
    // binary that isn't on PATH can still be spawned correctly.
    if executable == crate::engine::ENGINE_HARNESS_ID {
        if let Some(r) = crate::engine::resolve() {
            return r.path.to_string_lossy().into_owned();
        }
    }
    executable.to_string()
}

fn executable_exists_in_paths<I>(executable: &str, paths: I) -> bool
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

#[cfg(any(windows, test))]
fn resolve_executable_in_paths_for_windows<I>(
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
fn executable_candidates<'a>(
    path: &'a Path,
    executable: &'a str,
) -> impl Iterator<Item = PathBuf> + 'a {
    windows_executable_candidates(path, executable, pathext_extensions()).into_iter()
}

#[cfg(windows)]
fn pathext_extensions() -> Vec<String> {
    env::var_os("PATHEXT")
        .map(|value| {
            env::split_paths(&value)
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| vec![".COM".into(), ".EXE".into(), ".BAT".into(), ".CMD".into()])
}

#[cfg(windows)]
fn windows_executable_candidates(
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
fn executable_candidates<'a>(
    path: &'a Path,
    executable: &'a str,
) -> impl Iterator<Item = PathBuf> + 'a {
    std::iter::once(path.join(executable))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// Hermetic command construction against an injected spec set — bypass
    /// off, identity program resolution — so tests never read process env
    /// (COVEN_HARNESS_ADAPTER_*, COVEN_CLAUDE_BYPASS_*, PATH/engine state).
    fn command_parts_in_specs(
        specs: &[HarnessCommandSpec],
        harness_id: &str,
        prompt: &str,
        mode: HarnessLaunchMode,
        hint: Option<&ConversationHint>,
        familiar: Option<&FamiliarContext>,
        options: HarnessLaunchOptions<'_>,
    ) -> Result<(String, Vec<String>)> {
        command_parts_with_specs(
            specs,
            harness_id,
            prompt,
            mode,
            hint,
            familiar,
            options,
            false,
            false,
            |executable| executable.to_string(),
        )
    }

    /// [`command_parts_in_specs`] against the built-in spec set.
    fn command_parts_with_built_ins(
        harness_id: &str,
        prompt: &str,
        mode: HarnessLaunchMode,
        hint: Option<&ConversationHint>,
        familiar: Option<&FamiliarContext>,
        options: HarnessLaunchOptions<'_>,
    ) -> Result<(String, Vec<String>)> {
        command_parts_in_specs(
            &built_in_harness_specs(),
            harness_id,
            prompt,
            mode,
            hint,
            familiar,
            options,
        )
    }

    #[test]
    fn executable_exists_in_paths_finds_matching_file() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let executable_name = if cfg!(windows) { "codex.exe" } else { "codex" };
        let executable = temp_dir.path().join(executable_name);
        fs::write(&executable, "")?;
        make_executable(&executable)?;

        assert!(executable_exists_in_paths(
            "codex",
            vec![temp_dir.path().to_path_buf()]
        ));
        Ok(())
    }

    #[test]
    fn executable_exists_in_paths_returns_false_when_missing() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;

        assert!(!executable_exists_in_paths(
            "claude",
            vec![temp_dir.path().to_path_buf()]
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn executable_exists_in_paths_rejects_non_executable_file() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        fs::write(temp_dir.path().join("codex"), "")?;

        assert!(!executable_exists_in_paths(
            "codex",
            vec![temp_dir.path().to_path_buf()]
        ));
        Ok(())
    }

    #[test]
    fn executable_exists_in_paths_rejects_paths() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let executable = temp_dir.path().join("codex");
        fs::write(&executable, "")?;
        make_executable(&executable)?;

        assert!(!executable_exists_in_paths(
            temp_dir.path().join("codex").to_string_lossy().as_ref(),
            vec![temp_dir.path().to_path_buf()]
        ));
        Ok(())
    }

    #[test]
    fn windows_spawn_resolution_prefers_cmd_shim_over_extensionless_npm_shim() -> anyhow::Result<()>
    {
        let temp_dir = tempfile::tempdir()?;
        fs::write(temp_dir.path().join("codex"), "#!/bin/sh\n")?;
        fs::write(temp_dir.path().join("codex.cmd"), "@echo off\r\n")?;

        let resolved = resolve_executable_in_paths_for_windows(
            "codex",
            vec![temp_dir.path().to_path_buf()],
            vec![".cmd".to_string(), ".exe".to_string()],
        )
        .expect("codex.cmd should be selected");

        assert_eq!(resolved, temp_dir.path().join("codex.cmd"));
        Ok(())
    }

    #[test]
    fn windows_spawn_resolution_honors_pathext_across_path_directories() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let npm_bin = temp_dir.path().join("npm");
        let app_bin = temp_dir.path().join("app");
        fs::create_dir_all(&npm_bin)?;
        fs::create_dir_all(&app_bin)?;
        fs::write(npm_bin.join("codex.cmd"), "@echo off\r\n")?;
        // Match the simulated PATHEXT spelling exactly so the Windows
        // algorithm can be tested on a case-sensitive Unix filesystem.
        fs::write(app_bin.join("codex.EXE"), b"")?;

        let resolved = resolve_executable_in_paths_for_windows(
            "codex",
            vec![npm_bin, app_bin.clone()],
            vec![".EXE".to_string(), ".CMD".to_string()],
        )
        .expect("codex.exe should win PATHEXT precedence");

        assert_eq!(
            resolved.to_string_lossy().to_ascii_lowercase(),
            app_bin
                .join("codex.exe")
                .to_string_lossy()
                .to_ascii_lowercase()
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_launch_argv_escaping_is_scoped_to_batch_modes_that_retain_the_shim() {
        let external_dir = r#"C:\Research & Evidence\資料 ^ 100%!"#;
        let native = sanitize_argv_for_program(
            "codex",
            HarnessLaunchMode::Interactive,
            r"C:\Tools\codex.exe",
            vec![external_dir.to_string()],
        );
        assert_eq!(native, [external_dir]);
        let noninteractive_batch = sanitize_argv_for_program(
            "codex",
            HarnessLaunchMode::NonInteractive,
            r"C:\Tools\codex.cmd",
            vec![external_dir.to_string()],
        );
        assert_eq!(noninteractive_batch, [external_dir]);
        let interactive_batch = sanitize_argv_for_program(
            "codex",
            HarnessLaunchMode::Interactive,
            r"C:\Tools\codex.cmd",
            vec![external_dir.to_string()],
        );
        assert_eq!(
            interactive_batch,
            [escape_cmd_shim_metacharacters(external_dir)]
        );
    }

    #[test]
    fn built_in_harnesses_list_bundled_adapters_in_order() {
        let harnesses = built_in_harnesses();

        assert_eq!(harnesses.len(), 4);
        assert_eq!(harnesses[0].id, "codex");
        assert_eq!(harnesses[0].label, "Codex");
        assert_eq!(harnesses[0].executable, "codex");
        assert_eq!(harnesses[1].id, "claude");
        assert_eq!(harnesses[1].label, "Claude Code");
        assert_eq!(harnesses[1].executable, "claude");
        assert_eq!(harnesses[2].id, "coven-code");
        assert_eq!(harnesses[2].label, "Coven Code");
        assert_eq!(harnesses[2].executable, "coven-code");
        assert_eq!(harnesses[3].id, "copilot");
        assert_eq!(harnesses[3].label, "Copilot CLI");
        assert_eq!(harnesses[3].executable, "copilot");
    }

    #[test]
    fn built_in_harnesses_include_first_run_recovery_commands() {
        let harnesses = built_in_harnesses();
        let codex = harnesses
            .iter()
            .find(|harness| harness.id == "codex")
            .expect("codex harness should exist");
        let claude = harnesses
            .iter()
            .find(|harness| harness.id == "claude")
            .expect("claude harness should exist");
        let copilot = harnesses
            .iter()
            .find(|harness| harness.id == "copilot")
            .expect("copilot harness should exist");

        assert!(codex.install_hint.contains("npm install -g @openai/codex"));
        assert!(codex.install_hint.contains("brew install --cask codex"));
        assert!(codex.install_hint.contains("codex"));
        assert!(codex.install_hint.contains("PATH"));

        assert!(claude
            .install_hint
            .contains("npm install -g @anthropic-ai/claude-code"));
        assert!(claude.install_hint.contains("claude auth login"));
        assert!(!claude.install_hint.contains("claude doctor"));
        assert!(claude.install_hint.contains("claude"));
        assert!(claude.install_hint.contains("PATH"));

        assert!(copilot
            .install_hint
            .contains("npm install -g @github/copilot"));
        assert!(copilot
            .install_hint
            .contains("brew install --cask copilot-cli"));
        assert!(copilot.install_hint.contains("copilot login"));
        assert!(copilot.install_hint.contains("PATH"));
    }

    #[test]
    fn command_parts_for_known_harnesses_append_interactive_prompt() -> anyhow::Result<()> {
        assert_eq!(
            command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::Interactive)?,
            (
                "codex".to_string(),
                vec!["--".to_string(), "fix tests".to_string()]
            )
        );
        assert_eq!(
            command_parts_for_harness("claude", "polish ui", HarnessLaunchMode::Interactive)?,
            (
                "claude".to_string(),
                vec!["--".to_string(), "polish ui".to_string()]
            )
        );
        Ok(())
    }

    #[test]
    fn command_parts_for_known_harnesses_use_noninteractive_entrypoints() -> anyhow::Result<()> {
        assert_eq!(
            command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?,
            (
                "codex".to_string(),
                vec![
                    "exec".to_string(),
                    "--skip-git-repo-check".to_string(),
                    "--color".to_string(),
                    "never".to_string(),
                    "--".to_string(),
                    "fix tests".to_string(),
                ]
            )
        );
        assert_eq!(
            command_parts_for_harness("claude", "polish ui", HarnessLaunchMode::NonInteractive)?,
            (
                "claude".to_string(),
                vec![
                    "--print".to_string(),
                    "--".to_string(),
                    "polish ui".to_string()
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn dash_prefixed_prompts_stay_positional_behind_double_dash() -> anyhow::Result<()> {
        // A prompt starting with `-` must never parse as harness flags.
        for mode in [
            HarnessLaunchMode::Interactive,
            HarnessLaunchMode::NonInteractive,
        ] {
            for harness in ["codex", "claude"] {
                let (_, args) = command_parts_for_harness(harness, "--version; rm -rf /", mode)?;
                let separator = args
                    .iter()
                    .position(|a| a == "--")
                    .expect("args must contain the options terminator");
                assert_eq!(args[separator + 1], "--version; rm -rf /");
                assert_eq!(
                    args.len(),
                    separator + 2,
                    "prompt must be the final argv entry"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn command_spec_supports_prefix_args_for_future_harnesses() {
        let spec = HarnessCommandSpec {
            id: "future".to_string(),
            label: "Future Harness".to_string(),
            executable: "future".to_string(),
            prompt_flag: None,
            interactive_prompt_flag: None,
            interactive_prompt_prefix_args: vec!["chat".to_string()],
            non_interactive_prompt_prefix_args: vec!["exec".to_string(), "-q".to_string()],
            install_hint: "Install the future harness.".to_string(),
            source: "manifest".to_string(),
            manifest_path: None,
            system_prompt_flag: None,
            model_flag: None,
            model_arg_template: None,
            model_id_transform: ModelIdTransform::StripProvider,
            sandbox: None,
            add_dir_flag: None,
            capabilities: Capabilities::BASELINE,
            stream_args: None,
            stream_protocol: StreamProtocol::default(),
            effort_flag: None,
            models_command: None,
            continuity_args: None,
        };

        assert_eq!(
            spec.prompt_args("hello", HarnessLaunchMode::Interactive),
            vec!["chat".to_string(), "--".to_string(), "hello".to_string()]
        );
        assert_eq!(
            spec.prompt_args("hello", HarnessLaunchMode::NonInteractive),
            vec![
                "exec".to_string(),
                "-q".to_string(),
                "--".to_string(),
                "hello".to_string()
            ]
        );
    }

    #[test]
    fn command_parts_reject_unknown_harnesses() {
        assert!(
            command_parts_for_harness("shell", "hello", HarnessLaunchMode::Interactive)
                .unwrap_err()
                .to_string()
                .contains("unsupported harness")
        );
        assert!(
            command_parts_for_harness("hermes", "hello", HarnessLaunchMode::Interactive)
                .unwrap_err()
                .to_string()
                .contains("unsupported harness")
        );
    }

    #[test]
    fn unsupported_harness_message_points_to_external_adapter_manifest() {
        let message = unsupported_harness_message("hermes", &["codex", "claude"]);

        assert!(message.contains("unsupported harness `hermes`"));
        assert!(message.contains("Configured harnesses: codex, claude"));
        assert!(message.contains(EXTERNAL_ADAPTER_MANIFEST_ENV));
        assert!(message.contains(EXTERNAL_ADAPTER_DIRS_ENV));
        assert!(message.contains("coven adapter doctor hermes"));
    }

    #[test]
    fn unsupported_grok_message_points_to_trusted_recipe() {
        let message = unsupported_harness_message("grok", &["codex", "claude"]);

        assert!(message.contains("coven adapter install grok"));
        assert!(message.contains("coven adapter doctor grok"));
    }

    #[test]
    fn unsupported_opencode_message_points_to_trusted_recipe() {
        let message = unsupported_harness_message("opencode", &["codex", "claude"]);

        assert!(message.contains("coven adapter install opencode"));
        assert!(message.contains("coven adapter doctor opencode"));
    }

    #[test]
    fn unsupported_message_for_an_unknown_harness_lists_every_recipe() {
        let message = unsupported_harness_message("not-a-real-harness", &["codex"]);

        assert!(message.contains("Known installable adapter recipes: agy, grok, hermes, opencode."));
    }

    #[test]
    fn trusted_recipe_bytes_match_coven_runtimes_commit_7c093e5() {
        use sha2::{Digest, Sha256};

        for (id, expected_sha256) in [
            (
                "grok",
                "411d9d970bca7257e17481ba5ae04ef714fd85d031b6e2ee1c4bf843d1f6eb76",
            ),
            (
                "hermes",
                "85421471710e0a736d72f370c69361951731f2d63e255f271724a510bba5d8ef",
            ),
            (
                "opencode",
                "7d28d65e9776962c710da234c4e5c1fb9a4faee67467b02e0cbfe0e487c7520b",
            ),
        ] {
            let manifest = known_adapter_manifest(id).expect("known recipe");
            let actual_sha256 = Sha256::digest(manifest.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            assert_eq!(actual_sha256, expected_sha256, "{id}");
        }
    }

    #[test]
    fn cave_hermes_1_0_2_recipe_bytes_match_pr_465() {
        use sha2::{Digest, Sha256};

        for (platform, manifest, expected_sha256) in [
            (
                "posix",
                CAVE_HERMES_POSIX_1_0_2_MANIFEST,
                "d0ecc06979bb868e6ebf742a8babafbc2f39a759d369876096f919c4060ed7f1",
            ),
            (
                "windows",
                CAVE_HERMES_WINDOWS_1_0_2_MANIFEST,
                "1c0e97645a7fdb08e8d0c5ebc7994efa2de784f6ef818a55264cffe9e5723534",
            ),
        ] {
            let actual_sha256 = Sha256::digest(manifest.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            assert_eq!(actual_sha256, expected_sha256, "{platform}");
        }
    }

    #[test]
    fn trusted_recipe_size_candidates_cover_current_and_legacy_manifests() {
        for id in ["agy", "grok", "hermes", "opencode"] {
            let current = known_adapter_manifest(id).expect("current recipe");
            assert!(
                trusted_adapter_manifest_size_is_candidate(id, current.len() as u64),
                "{id} current"
            );

            for legacy in legacy_adapter_manifests(id) {
                assert!(
                    trusted_adapter_manifest_size_is_candidate(id, legacy.len() as u64),
                    "{id} legacy"
                );
            }

            let oversized = std::iter::once(current)
                .chain(legacy_adapter_manifests(id).iter().copied())
                .map(str::len)
                .max()
                .expect("at least the current recipe") as u64
                + 1;
            assert!(
                !trusted_adapter_manifest_size_is_candidate(id, oversized),
                "{id} oversized"
            );
        }

        assert!(!trusted_adapter_manifest_size_is_candidate(
            "unknown",
            HERMES_ADAPTER_MANIFEST.len() as u64
        ));
    }

    #[test]
    fn exact_legacy_trusted_recipes_load_current_recipe_in_memory() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        fs::create_dir_all(trusted_adapter_dir(&coven_home))?;

        for (id, legacy) in [
            ("grok", LEGACY_GROK_BUILD_ADAPTER_MANIFEST),
            ("hermes", LEGACY_HERMES_ADAPTER_MANIFEST),
            ("opencode", LEGACY_OPENCODE_ADAPTER_MANIFEST),
        ] {
            fs::write(trusted_adapter_manifest_path(&coven_home, id), legacy)?;
        }

        let sources = trusted_adapter_manifest_sources(&coven_home);
        assert_eq!(sources.len(), 3);
        for source in sources {
            let id = source
                .path()
                .file_stem()
                .and_then(|stem| stem.to_str())
                .expect("adapter id");
            assert!(trusted_adapter_manifest_matches_recipe(source.path(), id));
            match &source {
                AdapterManifestSource::TrustedRecipe { manifest, .. } => {
                    assert_eq!(
                        *manifest,
                        known_adapter_manifest(id).expect("current recipe")
                    );
                }
                AdapterManifestSource::Path(_) => panic!("legacy trusted source must migrate"),
            }
            let specs = source.load_specs(&built_in_harness_specs())?;
            let spec = specs
                .iter()
                .find(|spec| spec.id == id)
                .expect("migrated adapter");
            if id == "hermes" {
                assert_eq!(spec.executable, "hermes");
                assert_eq!(spec.prompt_flag.as_deref(), Some("--query"));
            }
            if matches!(id, "hermes" | "opencode") {
                assert_eq!(spec.model_id_transform, ModelIdTransform::Preserve);
            }
        }
        Ok(())
    }

    #[test]
    fn cave_hermes_1_0_2_recipes_load_current_recipe_in_memory() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        fs::create_dir_all(trusted_adapter_dir(&coven_home))?;
        let path = trusted_adapter_manifest_path(&coven_home, "hermes");

        for (platform, legacy) in [
            ("posix", CAVE_HERMES_POSIX_1_0_2_MANIFEST),
            ("windows", CAVE_HERMES_WINDOWS_1_0_2_MANIFEST),
        ] {
            fs::write(&path, legacy)?;
            assert!(
                trusted_adapter_manifest_matches_recipe(&path, "hermes"),
                "{platform} Cave 1.0.2 recipe"
            );

            let mut sources = trusted_adapter_manifest_sources(&coven_home);
            assert_eq!(sources.len(), 1, "{platform}");
            let specs = sources.remove(0).load_specs(&built_in_harness_specs())?;
            let hermes = specs
                .iter()
                .find(|spec| spec.id == "hermes")
                .expect("current Hermes recipe");
            assert_eq!(hermes.executable, "hermes", "{platform}");
            assert_eq!(hermes.prompt_flag.as_deref(), Some("--query"), "{platform}");
            assert_eq!(
                hermes.model_id_transform,
                ModelIdTransform::Preserve,
                "{platform}"
            );

            let mut modified = legacy.to_string();
            modified.replace_range(0..1, "[");
            assert_eq!(modified.len(), legacy.len(), "{platform}");
            fs::write(&path, modified)?;
            assert!(
                !trusted_adapter_manifest_matches_recipe(&path, "hermes"),
                "{platform} same-length mutation"
            );
        }
        Ok(())
    }

    #[test]
    fn modified_legacy_recipe_bytes_are_not_trusted() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        for (id, legacy) in [
            ("grok", LEGACY_GROK_BUILD_ADAPTER_MANIFEST),
            ("hermes", LEGACY_HERMES_ADAPTER_MANIFEST),
            ("opencode", LEGACY_OPENCODE_ADAPTER_MANIFEST),
        ] {
            let path = temp_dir.path().join(format!("{id}.json"));
            let mut modified = legacy.to_string();
            modified.replace_range(0..1, "[");
            assert_eq!(modified.len(), legacy.len(), "{id}");
            fs::write(&path, modified)?;
            assert!(!trusted_adapter_manifest_matches_recipe(&path, id), "{id}");
        }
        Ok(())
    }

    #[test]
    fn grok_recipe_matches_headless_cli_contract() -> anyhow::Result<()> {
        let specs = parse_external_harness_specs(
            GROK_BUILD_ADAPTER_MANIFEST,
            Path::new("grok.json"),
            &built_in_harness_specs(),
        )?;
        let grok = specs
            .iter()
            .find(|spec| spec.id == "grok")
            .expect("Grok Build recipe should parse");

        assert_eq!(grok.label, "Grok Build");
        assert_eq!(grok.executable, "grok");
        assert_eq!(grok.prompt_flag.as_deref(), Some("--single"));
        assert_eq!(grok.interactive_prompt_flag.as_deref(), Some("--single"));
        assert_eq!(grok.system_prompt_flag.as_deref(), Some("--rules"));
        assert_eq!(
            grok.model_args("xai/grok-build")?,
            ["--model", "grok-build"]
        );
        assert_eq!(
            grok.prompt_args("fix tests", HarnessLaunchMode::NonInteractive),
            [
                "--no-auto-update",
                "--no-alt-screen",
                "--output-format",
                "plain",
                "--single=fix tests",
            ]
        );
        assert_eq!(
            grok.sandbox_args(Permission::Full),
            ["--permission-mode", "bypassPermissions", "--sandbox", "off",]
        );
        assert_eq!(
            grok.sandbox_args(Permission::ReadOnly),
            ["--permission-mode", "default", "--sandbox", "read-only"]
        );
        assert!(grok.capabilities.preassigned_session_id);
        assert!(!grok.capabilities.stream);

        let session_id = "11111111-2222-4333-8444-555555555555";
        assert_eq!(
            continuity_args(
                grok,
                HarnessLaunchMode::NonInteractive,
                &ConversationHint::Init {
                    id: session_id.to_string(),
                },
            ),
            Some(vec![
                "--no-auto-update".to_string(),
                "--no-alt-screen".to_string(),
                "--output-format".to_string(),
                "plain".to_string(),
                "--session-id".to_string(),
                session_id.to_string(),
            ])
        );
        assert_eq!(
            continuity_args(
                grok,
                HarnessLaunchMode::NonInteractive,
                &ConversationHint::Resume {
                    id: session_id.to_string(),
                },
            ),
            Some(vec![
                "--no-auto-update".to_string(),
                "--no-alt-screen".to_string(),
                "--output-format".to_string(),
                "plain".to_string(),
                "--resume".to_string(),
                session_id.to_string(),
            ])
        );
        Ok(())
    }

    #[test]
    fn installed_grok_recipe_constructs_complete_launch_argv() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        let adapter_dir = trusted_adapter_dir(&coven_home);
        fs::create_dir_all(&adapter_dir)?;
        fs::write(
            trusted_adapter_manifest_path(&coven_home, "grok"),
            GROK_BUILD_ADAPTER_MANIFEST,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            coven_home: Some(coven_home),
            ..Default::default()
        })?;
        let familiar = FamiliarContext {
            id: "charm".to_string(),
            display_name: "Charm".to_string(),
            role: None,
        };
        let conversation = ConversationHint::Init {
            id: "11111111-2222-4333-8444-555555555555".to_string(),
        };

        let parts = command_parts_in_specs(
            &specs,
            "grok",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            Some(&conversation),
            Some(&familiar),
            HarnessLaunchOptions {
                model: Some("xai/grok-build"),
                permission: Some(Permission::ReadOnly),
                ..Default::default()
            },
        )?;

        assert_eq!(
            parts,
            (
                "grok".to_string(),
                vec![
                    "--model".to_string(),
                    "grok-build".to_string(),
                    "--permission-mode".to_string(),
                    "default".to_string(),
                    "--sandbox".to_string(),
                    "read-only".to_string(),
                    "--rules".to_string(),
                    familiar.identity_preamble(),
                    "--no-auto-update".to_string(),
                    "--no-alt-screen".to_string(),
                    "--output-format".to_string(),
                    "plain".to_string(),
                    "--session-id".to_string(),
                    conversation.id().to_string(),
                    "--single=fix tests".to_string(),
                ],
            )
        );
        Ok(())
    }

    /// A `--permission`-omitted launch must not silently invent a sandbox
    /// flag for grok: per the recipe's own doc comment, Grok's headless
    /// default has not been verified as non-blocking, so this documents
    /// today's actual behavior (no sandbox/permission-mode flag at all)
    /// rather than assume it's safe.
    #[test]
    fn installed_grok_recipe_omits_sandbox_flags_when_permission_is_unset() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        let adapter_dir = trusted_adapter_dir(&coven_home);
        fs::create_dir_all(&adapter_dir)?;
        fs::write(
            trusted_adapter_manifest_path(&coven_home, "grok"),
            GROK_BUILD_ADAPTER_MANIFEST,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            coven_home: Some(coven_home),
            ..Default::default()
        })?;

        let (_, args) = command_parts_in_specs(
            &specs,
            "grok",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions::default(),
        )?;

        assert!(!args.contains(&"--permission-mode".to_string()));
        assert!(!args.contains(&"--sandbox".to_string()));
        Ok(())
    }

    /// The session settings `coven run agy --permission read-only` passes.
    /// Kept as one constant so the argv tests and the JSON-shape test agree.
    const AGY_READ_ONLY_SETTINGS_ARG: &str =
        r#"--settings={"permissions":{"deny":["write_file(*)","command(*)"]}}"#;

    fn agy_recipe_spec() -> anyhow::Result<HarnessCommandSpec> {
        let specs = parse_external_harness_specs(
            AGY_ADAPTER_MANIFEST,
            Path::new("agy.json"),
            &built_in_harness_specs(),
        )?;
        Ok(specs
            .into_iter()
            .find(|spec| spec.id == "agy")
            .expect("Antigravity CLI recipe should parse"))
    }

    fn installed_agy_specs() -> anyhow::Result<(tempfile::TempDir, Vec<HarnessCommandSpec>)> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        fs::create_dir_all(trusted_adapter_dir(&coven_home))?;
        fs::write(
            trusted_adapter_manifest_path(&coven_home, "agy"),
            known_adapter_manifest("agy").expect("agy is an installable recipe"),
        )?;
        let specs = configured_harness_specs_from(&AdapterEnv {
            coven_home: Some(coven_home),
            ..Default::default()
        })?;
        Ok((temp_dir, specs))
    }

    /// Cave writes this manifest into COVEN_HOME/adapters/agy.json from the
    /// coven-runtimes registry entry. A daemon started outside Cave has no
    /// COVEN_HARNESS_ADAPTER_DIRS, so it trusts that file only when the bytes
    /// equal this recipe.
    #[test]
    fn agy_recipe_bytes_match_the_manifest_cave_writes_from_the_registry() -> anyhow::Result<()> {
        let cave = include_str!("../tests/fixtures/agy/cave-registry-manifest.json");
        assert_eq!(AGY_ADAPTER_MANIFEST, cave);
        let temp_dir = tempfile::tempdir()?;
        let path = temp_dir.path().join("agy.json");
        fs::write(&path, cave)?;
        assert!(trusted_adapter_manifest_matches_recipe(&path, "agy"));
        Ok(())
    }

    #[test]
    fn agy_is_an_installable_recipe_and_not_a_bundled_default() {
        assert_eq!(known_adapter_manifest("agy"), Some(AGY_ADAPTER_MANIFEST));
        assert!(known_adapter_recipe_names().contains(&"agy"));
        assert!(
            built_in_harness_specs().iter().all(|spec| spec.id != "agy"),
            "agy must stay an opt-in recipe"
        );
    }

    #[test]
    fn unsupported_agy_message_points_to_trusted_recipe() {
        let message = unsupported_harness_message("agy", &["codex", "claude"]);

        assert!(message.contains("coven adapter install agy"));
        assert!(message.contains("coven adapter doctor agy"));
    }

    #[test]
    fn agy_recipe_matches_headless_cli_contract() -> anyhow::Result<()> {
        let agy = agy_recipe_spec()?;

        assert_eq!(agy.label, "Antigravity CLI");
        assert_eq!(agy.executable, "agy");
        assert_eq!(agy.prompt_flag.as_deref(), Some("--print"));
        assert_eq!(
            agy.interactive_prompt_flag.as_deref(),
            Some("--prompt-interactive")
        );
        // agy has no system-prompt flag: identity rides in the prompt.
        assert_eq!(agy.system_prompt_flag, None);
        assert_eq!(
            agy.model_args("google/gemini-4-neon")?,
            ["--model", "gemini-4-neon"]
        );
        assert_eq!(
            agy.prompt_args("fix tests", HarnessLaunchMode::NonInteractive),
            ["--output-format", "text", "--print=fix tests"]
        );
        assert_eq!(
            agy.prompt_args("fix tests", HarnessLaunchMode::Interactive),
            ["--prompt-interactive=fix tests"]
        );
        assert_eq!(
            agy.add_dir_args(&["/tmp/a".to_string(), "/tmp/b".to_string()]),
            ["--add-dir", "/tmp/a", "--add-dir", "/tmp/b"]
        );
        assert_eq!(
            agy.sandbox_args(Permission::Full),
            ["--mode", "accept-edits"]
        );
        assert_eq!(
            agy.sandbox_args(Permission::ReadOnly),
            [AGY_READ_ONLY_SETTINGS_ARG]
        );
        assert!(!agy.capabilities.preassigned_session_id);
        Ok(())
    }

    /// agy rejects a stray positional argument, so a prompt can only travel
    /// as the value of `--print`. The `=` form keeps a prompt that looks like
    /// a flag from being parsed as one.
    #[test]
    fn agy_prompt_that_looks_like_a_flag_stays_the_prompt() -> anyhow::Result<()> {
        let agy = agy_recipe_spec()?;

        for prompt in ["-x", "--dangerously-skip-permissions", "--print=other"] {
            let args = agy.prompt_args(prompt, HarnessLaunchMode::NonInteractive);
            assert_eq!(args.last(), Some(&format!("--print={prompt}")), "{prompt}");
            assert_eq!(args.len(), 3, "{prompt}");
        }
        Ok(())
    }

    /// The read-only mapping is one argv entry holding a JSON object. Pin the
    /// object's meaning, not only its bytes, so an edit that leaves valid
    /// JSON but drops a deny rule fails here.
    #[test]
    fn agy_read_only_settings_deny_writes_and_commands() -> anyhow::Result<()> {
        let agy = agy_recipe_spec()?;
        let args = agy.sandbox_args(Permission::ReadOnly);
        assert_eq!(args.len(), 1);
        let json = args[0]
            .strip_prefix("--settings=")
            .expect("read-only must bind session settings with `=`");
        let settings: serde_json::Value = serde_json::from_str(json)?;

        assert_eq!(
            settings,
            serde_json::json!({
                "permissions": { "deny": ["write_file(*)", "command(*)"] }
            })
        );
        Ok(())
    }

    /// agy cannot be handed a session id up front, and resuming needs an id
    /// only its own output reveals. Until Coven reads that id, every turn is
    /// a fresh conversation and no continuity flag may be invented.
    #[test]
    fn agy_recipe_declares_stream_effort_and_model_listing() -> anyhow::Result<()> {
        let agy = agy_recipe_spec()?;

        assert!(agy.capabilities.stream);
        assert!(agy.capabilities.think);
        assert!(agy.capabilities.speed);
        assert_eq!(agy.stream_protocol, StreamProtocol::AgyStreamJson);
        assert_eq!(
            agy.stream_args,
            Some(StreamArgs {
                prefix_args: vec![
                    "--output-format".to_string(),
                    "stream-json".to_string(),
                    "--input-format".to_string(),
                    "stream-json".to_string(),
                ],
                session_id_flag: None,
                resume_flag: None,
            })
        );
        assert_eq!(agy.effort_flag.as_deref(), Some("--effort"));
        assert_eq!(agy.models_command, Some(vec!["models".to_string()]));
        Ok(())
    }

    #[test]
    fn agy_edit_policy_only_permits_streamed_edits() -> anyhow::Result<()> {
        let (_temp_dir, specs) = installed_agy_specs()?;
        let build = |mode| {
            command_parts_in_specs(
                &specs,
                "agy",
                "not argv",
                mode,
                None,
                None,
                HarnessLaunchOptions {
                    launch_policy: Some(&LaunchPolicy::AntigravityEditTurn),
                    ..Default::default()
                },
            )
        };
        let (_, args) = build(HarnessLaunchMode::Stream)?;
        assert_eq!(
            args,
            [
                "--mode",
                "accept-edits",
                r#"--settings={"permissions":{"deny":["command(*)"]}}"#,
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json"
            ]
        );
        assert!(build(HarnessLaunchMode::NonInteractive).is_err());
        Ok(())
    }
    #[test]
    fn agy_chat_applies_the_enforced_read_only_recipe_to_streams() -> anyhow::Result<()> {
        let (_temp_dir, specs) = installed_agy_specs()?;
        let policy = LaunchPolicy::EnforcedPermission(Permission::ReadOnly);
        let (_, args) = command_parts_in_specs(
            &specs,
            "agy",
            "never an argv",
            HarnessLaunchMode::Stream,
            None,
            None,
            HarnessLaunchOptions {
                launch_policy: Some(&policy),
                ..Default::default()
            },
        )?;
        assert_eq!(
            args,
            [
                AGY_READ_ONLY_SETTINGS_ARG,
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json"
            ]
        );
        Ok(())
    }

    /// A stream session takes its prompts on stdin, so the launch carries no
    /// prompt argument: `agy` drops a `--print` prompt in that mode.
    #[test]
    fn installed_agy_recipe_launches_a_stream_session_without_a_prompt_argument(
    ) -> anyhow::Result<()> {
        let (_temp_dir, specs) = installed_agy_specs()?;

        let parts = command_parts_in_specs(
            &specs,
            "agy",
            "",
            HarnessLaunchMode::Stream,
            None,
            None,
            HarnessLaunchOptions {
                model: Some("google/gemini-4-neon"),
                think: true,
                ..Default::default()
            },
        )?;

        assert_eq!(
            parts,
            (
                "agy".to_string(),
                vec![
                    "--model".to_string(),
                    "gemini-4-neon".to_string(),
                    "--effort".to_string(),
                    "high".to_string(),
                    "--output-format".to_string(),
                    "stream-json".to_string(),
                    "--input-format".to_string(),
                    "stream-json".to_string(),
                ],
            )
        );
        assert_eq!(
            declared_stream_protocol_in(&specs, "agy"),
            StreamProtocol::AgyStreamJson
        );
        Ok(())
    }

    #[test]
    fn installed_agy_recipe_maps_think_and_speed_to_effort() -> anyhow::Result<()> {
        let (_temp_dir, specs) = installed_agy_specs()?;
        let effort = |options: HarnessLaunchOptions<'_>| -> anyhow::Result<Option<String>> {
            let (_, args) = command_parts_in_specs(
                &specs,
                "agy",
                "hi",
                HarnessLaunchMode::NonInteractive,
                None,
                None,
                options,
            )?;
            Ok(args
                .iter()
                .position(|arg| arg == "--effort")
                .map(|at| args[at + 1].clone()))
        };

        assert_eq!(effort(HarnessLaunchOptions::default())?, None);
        assert_eq!(
            effort(HarnessLaunchOptions {
                think: true,
                ..Default::default()
            })?
            .as_deref(),
            Some("high")
        );
        for (speed, level) in [
            (HarnessSpeed::Fast, "low"),
            (HarnessSpeed::Balanced, "medium"),
            (HarnessSpeed::Thorough, "high"),
        ] {
            assert_eq!(
                effort(HarnessLaunchOptions {
                    speed: Some(speed),
                    ..Default::default()
                })?
                .as_deref(),
                Some(level)
            );
        }
        Ok(())
    }

    fn effort_test_manifest(extra: &str) -> String {
        format!(
            r#"{{"adapters":[{{"id":"custom","label":"Custom","executable":"custom",
            "interactive_prompt_prefix_args":[],"non_interactive_prompt_prefix_args":[],
            "install_hint":"Install custom."{extra}}}]}}"#
        )
    }

    fn parse_custom(extra: &str) -> anyhow::Result<Vec<HarnessCommandSpec>> {
        parse_external_harness_specs(
            &effort_test_manifest(extra),
            Path::new("custom.json"),
            &built_in_harness_specs(),
        )
    }

    /// The effort flag is the adapter's declaration: no harness id is special.
    #[test]
    fn effort_flag_is_declared_by_the_adapter_not_by_its_id() -> anyhow::Result<()> {
        let mut specs = built_in_harness_specs();
        specs.extend(parse_custom(
            r#","capabilities":{"think":true},"effort_flag":"--reasoning-effort""#,
        )?);
        let (_, args) = command_parts_in_specs(
            &specs,
            "custom",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                think: true,
                ..Default::default()
            },
        )?;
        assert_eq!(args[..2], ["--reasoning-effort", "high"]);

        let mut legacy = built_in_harness_specs();
        legacy.extend(parse_custom(r#","capabilities":{"think":true}"#)?);
        let (_, args) = command_parts_in_specs(
            &legacy,
            "custom",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                think: true,
                ..Default::default()
            },
        )?;
        assert!(
            !args.iter().any(|arg| arg == "high"),
            "an adapter that declares no effort flag gets no effort argument"
        );
        Ok(())
    }

    #[test]
    fn built_in_effort_flags_match_the_harnesses_that_take_one() {
        let specs = built_in_harness_specs();
        let flag = |id: &str| {
            specs
                .iter()
                .find(|spec| spec.id == id)
                .and_then(|spec| spec.effort_flag.clone())
        };
        assert_eq!(flag("claude").as_deref(), Some("--effort"));
        assert_eq!(flag("copilot").as_deref(), Some("--effort"));
        assert_eq!(
            flag(crate::engine::ENGINE_HARNESS_ID).as_deref(),
            Some("--effort")
        );
        assert_eq!(flag("codex"), None);
    }

    #[test]
    fn manifest_rejects_effort_stream_protocol_and_model_listing_that_cannot_work() {
        for (extra, expected) in [
            (r#","effort_flag":"--effort""#, "effort_flag"),
            (
                r#","capabilities":{"think":true},"effort_flag":"  ""#,
                "effort_flag",
            ),
            (r#","stream_protocol":"agy-stream-json""#, "stream_protocol"),
            (r#","models_command":[]"#, "models_command"),
            (r#","models_command":["models"," "]"#, "models_command"),
        ] {
            let Err(error) = parse_custom(extra) else {
                panic!("a manifest with {extra} must be rejected");
            };
            assert!(
                format!("{error:#}").contains(expected),
                "the refusal for {extra} must name `{expected}`: {error:#}"
            );
        }
    }

    #[test]
    fn a_one_shot_stream_prompt_uses_the_declared_prompt_flag() -> anyhow::Result<()> {
        let (_temp_dir, specs) = installed_agy_specs()?;
        assert_eq!(
            stream_prompt_args_in(&specs, "agy", "-x explain"),
            ["--print=-x explain"]
        );
        assert_eq!(
            stream_prompt_args_in(&specs, "claude", "-x explain"),
            ["--", "-x explain"]
        );
        assert_eq!(
            declared_stream_protocol_in(&specs, "claude"),
            StreamProtocol::ClaudeStreamJson
        );
        assert_eq!(
            declared_stream_protocol_in(&specs, "no-such-harness"),
            StreamProtocol::ClaudeStreamJson
        );
        Ok(())
    }

    #[test]
    fn only_an_adapter_that_declares_a_model_listing_has_a_models_command() -> anyhow::Result<()> {
        let (_temp_dir, specs) = installed_agy_specs()?;
        assert_eq!(
            models_command_in(&specs, "agy"),
            Some(("agy".to_string(), vec!["models".to_string()]))
        );
        assert_eq!(models_command_in(&specs, "claude"), None);
        assert_eq!(models_command_in(&specs, "no-such-harness"), None);
        Ok(())
    }

    /// The chat app resumes a conversation only when it can name it up front
    /// or capture its id. `agy` offers neither outside the stream itself.
    #[test]
    fn agy_chat_sessions_do_not_claim_cross_launch_resume() -> anyhow::Result<()> {
        assert!(!spec_supports_chat_resume(&agy_recipe_spec()?));
        Ok(())
    }

    #[test]
    fn agy_recipe_declares_no_session_continuity() -> anyhow::Result<()> {
        let agy = agy_recipe_spec()?;
        let id = "11111111-2222-4333-8444-555555555555".to_string();

        assert_eq!(agy.continuity_args, None);
        assert_eq!(
            continuity_args(
                &agy,
                HarnessLaunchMode::NonInteractive,
                &ConversationHint::Init { id: id.clone() },
            ),
            None
        );
        assert_eq!(
            continuity_args(
                &agy,
                HarnessLaunchMode::NonInteractive,
                &ConversationHint::Resume { id },
            ),
            None
        );
        Ok(())
    }

    #[test]
    fn installed_agy_recipe_constructs_complete_launch_argv() -> anyhow::Result<()> {
        let (_temp_dir, specs) = installed_agy_specs()?;
        let familiar = FamiliarContext {
            id: "charm".to_string(),
            display_name: "Charm".to_string(),
            role: None,
        };
        let add_dirs = ["/tmp/a".to_string(), "/tmp/b".to_string()];

        let parts = command_parts_in_specs(
            &specs,
            "agy",
            "-x fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            Some(&familiar),
            HarnessLaunchOptions {
                model: Some("google/gemini-4-carbon-high"),
                permission: Some(Permission::ReadOnly),
                add_dirs: &add_dirs,
                ..Default::default()
            },
        )?;

        assert_eq!(
            parts,
            (
                "agy".to_string(),
                vec![
                    "--model".to_string(),
                    "gemini-4-carbon-high".to_string(),
                    AGY_READ_ONLY_SETTINGS_ARG.to_string(),
                    "--add-dir".to_string(),
                    "/tmp/a".to_string(),
                    "--add-dir".to_string(),
                    "/tmp/b".to_string(),
                    "--output-format".to_string(),
                    "text".to_string(),
                    format!("--print={}\n\n-x fix tests", familiar.identity_preamble()),
                ],
            )
        );
        Ok(())
    }

    /// `full` is `--mode accept-edits`, the maintainer's choice recorded on
    /// OpenCoven/coven-cave#6850. Against agy 1.5.27 it let file edits run in
    /// the working directory and every `--add-dir`, and denied edits outside
    /// them and every shell command. `--dangerously-skip-permissions` would
    /// allow all of those, outside writes included.
    #[test]
    fn installed_agy_recipe_maps_full_permission_to_accept_edits() -> anyhow::Result<()> {
        let (_temp_dir, specs) = installed_agy_specs()?;

        let (_, args) = command_parts_in_specs(
            &specs,
            "agy",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                permission: Some(Permission::Full),
                ..Default::default()
            },
        )?;

        assert_eq!(
            args,
            [
                "--mode",
                "accept-edits",
                "--output-format",
                "text",
                "--print=fix tests"
            ]
        );
        Ok(())
    }

    /// With `--permission` omitted Coven adds no permission argument, so agy
    /// runs in its own headless default. That default is not `full`; the docs
    /// page says so. This pins that Coven invents nothing.
    #[test]
    fn installed_agy_recipe_adds_no_permission_args_when_permission_is_unset() -> anyhow::Result<()>
    {
        let (_temp_dir, specs) = installed_agy_specs()?;

        let (_, args) = command_parts_in_specs(
            &specs,
            "agy",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions::default(),
        )?;

        assert_eq!(args, ["--output-format", "text", "--print=fix tests"]);
        Ok(())
    }

    #[test]
    fn opencode_recipe_matches_registry_contract() -> anyhow::Result<()> {
        let specs = parse_external_harness_specs(
            OPENCODE_ADAPTER_MANIFEST,
            Path::new("opencode.json"),
            &built_in_harness_specs(),
        )?;
        let opencode = specs
            .iter()
            .find(|spec| spec.id == "opencode")
            .expect("OpenCode recipe should parse");

        assert_eq!(opencode.label, "OpenCode");
        assert_eq!(opencode.executable, "opencode");
        // OpenCode keeps system prompts and tools in its own project config
        // (AGENTS.md / opencode.json); there is no flag surface for them.
        assert_eq!(opencode.prompt_flag, None);
        assert_eq!(opencode.system_prompt_flag, None);
        assert_eq!(
            opencode.model_args("anthropic/claude-sonnet-4-5")?,
            ["--model", "anthropic/claude-sonnet-4-5"]
        );
        // Non-interactive one-shots ride `opencode run` with the prompt as a
        // positional behind the options terminator.
        assert_eq!(
            opencode.prompt_args("fix tests", HarnessLaunchMode::NonInteractive),
            ["run", "--", "fix tests"]
        );
        assert!(!opencode.capabilities.stream);
        assert!(!opencode.capabilities.preassigned_session_id);
        assert!(!opencode.capabilities.think);
        assert!(!opencode.capabilities.speed);
        // No sandbox mapping declared: permission requests yield no argv.
        assert!(opencode.sandbox_args(Permission::Full).is_empty());
        assert!(opencode.sandbox_args(Permission::ReadOnly).is_empty());
        // No continuity args declared: conversation hints yield no argv, so
        // chat resume stays off for OpenCode.
        assert_eq!(
            continuity_args(
                opencode,
                HarnessLaunchMode::NonInteractive,
                &ConversationHint::Init {
                    id: "11111111-2222-4333-8444-555555555555".to_string(),
                },
            ),
            None
        );
        assert_eq!(
            continuity_args(
                opencode,
                HarnessLaunchMode::NonInteractive,
                &ConversationHint::Resume {
                    id: "11111111-2222-4333-8444-555555555555".to_string(),
                },
            ),
            None
        );
        Ok(())
    }

    #[test]
    fn opencode_recipe_is_byte_identical_to_its_installed_form() {
        // `trusted_adapter_manifest_matches_recipe` trusts a
        // `$COVEN_HOME/adapters/opencode.json` only when it byte-equals the
        // embedded recipe, and the Cave installs the registry manifest
        // verbatim — so the recipe must parse cleanly and round-trip as-is.
        assert_eq!(
            known_adapter_manifest("opencode"),
            Some(OPENCODE_ADAPTER_MANIFEST)
        );
        assert!(OPENCODE_ADAPTER_MANIFEST.ends_with("}\n"));
    }

    #[test]
    fn installed_opencode_recipe_constructs_complete_launch_argv() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        let adapter_dir = trusted_adapter_dir(&coven_home);
        fs::create_dir_all(&adapter_dir)?;
        fs::write(
            trusted_adapter_manifest_path(&coven_home, "opencode"),
            OPENCODE_ADAPTER_MANIFEST,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            coven_home: Some(coven_home),
            ..Default::default()
        })?;
        let familiar = FamiliarContext {
            id: "charm".to_string(),
            display_name: "Charm".to_string(),
            role: None,
        };

        let parts = command_parts_in_specs(
            &specs,
            "opencode",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            Some(&familiar),
            HarnessLaunchOptions {
                model: Some("anthropic/claude-sonnet-4-5"),
                permission: Some(Permission::ReadOnly),
                ..Default::default()
            },
        )?;

        // No system-prompt flag: identity prepends to the prompt. No sandbox
        // mapping: the permission request forwards no argv (the run layer
        // warns instead).
        assert_eq!(
            parts,
            (
                "opencode".to_string(),
                vec![
                    "--model".to_string(),
                    "anthropic/claude-sonnet-4-5".to_string(),
                    "run".to_string(),
                    "--".to_string(),
                    format!(
                        "{preamble}\n\nfix tests",
                        preamble = familiar.identity_preamble()
                    ),
                ],
            )
        );
        Ok(())
    }

    #[test]
    fn chat_resume_support_is_driven_by_declared_continuity() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        let adapter_dir = trusted_adapter_dir(&coven_home);
        fs::create_dir_all(&adapter_dir)?;
        fs::write(
            trusted_adapter_manifest_path(&coven_home, "grok"),
            GROK_BUILD_ADAPTER_MANIFEST,
        )?;
        fs::write(
            trusted_adapter_manifest_path(&coven_home, "opencode"),
            OPENCODE_ADAPTER_MANIFEST,
        )?;

        let harnesses = configured_chat_harnesses_from(&AdapterEnv {
            coven_home: Some(coven_home),
            ..Default::default()
        })?;
        let supports_resume = |id: &str| {
            harnesses
                .iter()
                .find(|harness| harness.summary.id == id)
                .is_some_and(|harness| harness.supports_chat_resume)
        };

        // Built-ins: claude/copilot pre-assign ids, codex captures its id
        // from first-turn output.
        assert!(supports_resume("claude"));
        assert!(supports_resume("codex"));
        assert!(supports_resume("copilot"));
        // The engine declares continuity args for `coven run` flows, but its
        // `--session-id` is a tracking tag, not a persistence key, so chat
        // resume stays off (see the carve-out on the function).
        assert!(!supports_resume(crate::engine::ENGINE_HARNESS_ID));
        // Installed adapters follow their declared continuity args.
        assert!(supports_resume("grok"));
        assert!(!supports_resume("opencode"));
        // Unknown / not-installed ids resolve to no spec, hence no resume.
        assert!(!supports_resume("hermes"));
        assert!(!supports_resume("not-a-real-harness"));
        Ok(())
    }

    #[test]
    fn external_manifest_can_register_hermes_without_making_it_built_in() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("adapters.json");
        fs::write(
            &manifest,
            r#"{
              "adapters": [
                {
                  "id": "hermes",
                  "label": "Hermes Agent",
                  "executable": "hermes",
                  "interactive_prompt_prefix_args": ["chat", "--source", "coven", "-q"],
                  "non_interactive_prompt_prefix_args": ["chat", "--source", "coven", "-Q", "-q"],
                  "install_hint": "Install Hermes Agent and configure it before using this adapter.",
                  "system_prompt_flag": null
                }
              ]
            }"#,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            manifest_path: Some(manifest.into()),
            ..Default::default()
        })?;
        let parts = command_parts_in_specs(
            &specs,
            "hermes",
            "audit repo",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions::default(),
        );

        assert_eq!(
            parts?,
            (
                "hermes".to_string(),
                vec![
                    "chat".to_string(),
                    "--source".to_string(),
                    "coven".to_string(),
                    "-Q".to_string(),
                    "-q".to_string(),
                    "--".to_string(),
                    "audit repo".to_string(),
                ]
            )
        );
        assert!(!built_in_harnesses()
            .iter()
            .any(|harness| harness.id == "hermes"));
        Ok(())
    }

    /// A streaming manifest adapter used by the capability-loader acceptance
    /// tests: declares stream mode, session pre-assignment, and a single-flag
    /// sandbox mapping — everything that used to require `id == "claude"`.
    const STREAMY_ADAPTER_MANIFEST: &str = r#"{
      "adapters": [
        {
          "id": "streamy",
          "label": "Streamy",
          "executable": "streamy",
          "interactive_prompt_prefix_args": [],
          "non_interactive_prompt_prefix_args": ["--print"],
          "install_hint": "Install streamy and add it to PATH.",
          "capabilities": { "stream": true, "preassigned_session_id": true },
          "sandbox": { "flag": "--permission-mode", "full": "bypass", "read_only": "plan" },
          "stream_args": {
            "prefix_args": ["--print", "--input-format", "stream-json", "--output-format", "stream-json"],
            "session_id_flag": "--session-id",
            "resume_flag": "--resume"
          }
        }
      ]
    }"#;

    /// The acceptance test for the whole coven-runtimes integration
    /// (integration.md): a manifest that declares `capabilities.stream` +
    /// `stream_args` is launched in stream mode — with its sandbox mapping
    /// applied — without any core edit.
    #[test]
    fn manifest_streaming_adapter_launches_in_stream_mode() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("streamy.json");
        fs::write(&manifest, STREAMY_ADAPTER_MANIFEST)?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            manifest_path: Some(manifest.into()),
            ..Default::default()
        })?;
        let capabilities = declared_capabilities_in(&specs, "streamy");
        let supports_stream = capabilities.stream;
        let supports_session = capabilities.preassigned_session_id;
        let parts = command_parts_in_specs(
            &specs,
            "streamy",
            "hello",
            HarnessLaunchMode::Stream,
            Some(&ConversationHint::Init {
                id: "abc-123".to_string(),
            }),
            None,
            HarnessLaunchOptions {
                permission: Some(Permission::ReadOnly),
                ..Default::default()
            },
        );

        assert!(supports_stream, "declared stream capability must gate in");
        assert!(supports_session);
        let (program, args) = parts?;
        assert_eq!(program, "streamy");
        assert_eq!(
            args,
            vec![
                "--permission-mode".to_string(),
                "plan".to_string(),
                "--print".to_string(),
                "--input-format".to_string(),
                "stream-json".to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--session-id".to_string(),
                "abc-123".to_string(),
            ]
        );
        Ok(())
    }

    /// A manifest adapter can declare flag-carried prompts (`promptFlag`,
    /// with an optional interactive-mode override), and argv construction
    /// binds the prompt via the `=` form in the matching mode.
    #[test]
    fn manifest_prompt_flags_bind_prompt_per_mode() -> anyhow::Result<()> {
        let raw = r#"{
          "adapters": [
            {
              "id": "copi",
              "label": "Copi",
              "executable": "copi",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["--quiet"],
              "install_hint": "Install copi.",
              "promptFlag": "--prompt",
              "interactivePromptFlag": "--interactive"
            }
          ]
        }"#;
        let specs =
            parse_external_harness_specs(raw, Path::new("copi.json"), &built_in_harness_specs())?;
        let copi = &specs[0];
        assert_eq!(copi.prompt_flag.as_deref(), Some("--prompt"));
        assert_eq!(
            copi.interactive_prompt_flag.as_deref(),
            Some("--interactive")
        );
        assert_eq!(
            copi.prompt_args("fix tests", HarnessLaunchMode::NonInteractive),
            vec!["--quiet".to_string(), "--prompt=fix tests".to_string()]
        );
        assert_eq!(
            copi.prompt_args("fix tests", HarnessLaunchMode::Interactive),
            vec!["--interactive=fix tests".to_string()]
        );

        // Without the interactive override, both modes share `promptFlag`.
        let shared = r#"{
          "adapters": [
            {
              "id": "copi",
              "label": "Copi",
              "executable": "copi",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": [],
              "install_hint": "Install copi.",
              "promptFlag": "-q"
            }
          ]
        }"#;
        let specs = parse_external_harness_specs(
            shared,
            Path::new("copi.json"),
            &built_in_harness_specs(),
        )?;
        assert_eq!(
            specs[0].prompt_args("hello", HarnessLaunchMode::Interactive),
            vec!["-q=hello".to_string()]
        );
        Ok(())
    }

    /// The argv-list sandbox form (GitHub Copilot CLI shape) maps
    /// `--permission` through for a manifest adapter.
    #[test]
    fn manifest_argv_list_sandbox_maps_permission() -> anyhow::Result<()> {
        let raw = r#"{
          "adapters": [
            {
              "id": "copi",
              "label": "Copi",
              "executable": "copi",
              "interactive_prompt_prefix_args": ["-i"],
              "non_interactive_prompt_prefix_args": ["-s", "-p"],
              "install_hint": "Install copi.",
              "sandbox": {
                "full_args": ["--allow-all"],
                "read_only_args": ["--deny-tool", "write"]
              }
            }
          ]
        }"#;
        let specs =
            parse_external_harness_specs(raw, Path::new("copi.json"), &built_in_harness_specs())?;
        let copi = &specs[0];
        assert!(copi.supports_permission());
        assert_eq!(
            copi.sandbox_args(Permission::Full),
            vec!["--allow-all".to_string()]
        );
        assert_eq!(
            copi.sandbox_args(Permission::ReadOnly),
            vec!["--deny-tool".to_string(), "write".to_string()]
        );
        Ok(())
    }

    /// A manifest adapter can declare its native add-dir trust flag (either
    /// key casing); omitting it keeps `--add-dir` a warned no-op.
    #[test]
    fn manifest_add_dir_flag_maps_repeatable_dirs() -> anyhow::Result<()> {
        let raw = r#"{
          "adapters": [
            {
              "id": "copi",
              "label": "Copi",
              "executable": "copi",
              "interactive_prompt_prefix_args": ["-i"],
              "non_interactive_prompt_prefix_args": ["-s", "-p"],
              "install_hint": "Install copi.",
              "addDirFlag": "--allow-dir"
            }
          ]
        }"#;
        let specs =
            parse_external_harness_specs(raw, Path::new("copi.json"), &built_in_harness_specs())?;
        let copi = &specs[0];
        assert!(copi.supports_add_dir());
        assert_eq!(
            copi.add_dir_args(&["/tmp/a".to_string(), "/tmp/b".to_string()]),
            vec![
                "--allow-dir".to_string(),
                "/tmp/a".to_string(),
                "--allow-dir".to_string(),
                "/tmp/b".to_string(),
            ]
        );

        let without = r#"{
          "adapters": [
            {
              "id": "plain",
              "label": "Plain",
              "executable": "plain",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["run"],
              "install_hint": "Install plain."
            }
          ]
        }"#;
        let specs = parse_external_harness_specs(
            without,
            Path::new("plain.json"),
            &built_in_harness_specs(),
        )?;
        assert!(!specs[0].supports_add_dir());
        Ok(())
    }

    #[test]
    fn manifest_capability_cross_checks_reject_undeclarable_configs() {
        let built_ins = built_in_harness_specs();
        let cases: &[(&str, &str)] = &[
            (
                // stream declared but no launch recipe
                r#"{"adapters":[{"id":"x","label":"X","executable":"x",
                    "interactive_prompt_prefix_args":[],
                    "non_interactive_prompt_prefix_args":["run"],
                    "install_hint":"hint",
                    "capabilities":{"stream":true}}]}"#,
                "declares `capabilities.stream` but no `stream_args`",
            ),
            (
                // stream_args without the capability is dead config
                r#"{"adapters":[{"id":"x","label":"X","executable":"x",
                    "interactive_prompt_prefix_args":[],
                    "non_interactive_prompt_prefix_args":["run"],
                    "install_hint":"hint",
                    "stream_args":{"prefix_args":["-p"]}}]}"#,
                "dead config",
            ),
            (
                // preassigned session id needs a flag to pass it with
                r#"{"adapters":[{"id":"x","label":"X","executable":"x",
                    "interactive_prompt_prefix_args":[],
                    "non_interactive_prompt_prefix_args":["run"],
                    "install_hint":"hint",
                    "capabilities":{"stream":true,"preassigned_session_id":true},
                    "stream_args":{"prefix_args":["-p"]}}]}"#,
                "no session id flag",
            ),
        ];
        for (raw, expected) in cases {
            let err = parse_external_harness_specs(raw, Path::new("x.json"), &built_ins)
                .expect_err("invalid capability config must be rejected");
            assert!(
                err.to_string().contains(expected),
                "expected `{expected}` in: {err:#}"
            );
        }
    }

    /// A manifest id that shadows a built-in harness must not fail the whole
    /// registry. A CLI upgrade can promote an adapter to built-in after a
    /// manifest for it was scaffolded (copilot, coven-code), and the old
    /// fatal error bricked every `coven run` — harnesses the manifest never
    /// mentioned included. The built-in wins; siblings still load.
    #[test]
    fn manifest_shadowing_built_in_is_skipped_not_fatal() -> anyhow::Result<()> {
        let raw = r#"{
          "adapters": [
            {
              "id": "codex",
              "label": "Codex (external)",
              "executable": "codex",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["exec"],
              "install_hint": "Install codex."
            },
            {
              "id": "sidecar",
              "label": "Sidecar",
              "executable": "sidecar",
              "interactive_prompt_prefix_args": [],
              "non_interactive_prompt_prefix_args": ["run"],
              "install_hint": "Install sidecar."
            }
          ]
        }"#;
        let specs = parse_external_harness_specs(
            raw,
            Path::new("adapters.json"),
            &built_in_harness_specs(),
        )?;
        let ids: Vec<&str> = specs.iter().map(|spec| spec.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["sidecar"],
            "shadowed built-in id must be skipped while the rest of the manifest loads"
        );
        Ok(())
    }

    /// End-to-end guard for the Cave regression: with a stale manifest that
    /// shadows `codex` configured through the adapter-dirs env, launching the
    /// built-in codex harness must still work instead of erroring at registry
    /// load.
    #[test]
    fn shadowing_manifest_does_not_break_built_in_launch() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        fs::write(
            temp_dir.path().join("codex.json"),
            r#"{
              "adapters": [
                {
                  "id": "codex",
                  "label": "Codex (stale scaffold)",
                  "executable": "codex",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": ["exec"],
                  "install_hint": "Install codex."
                }
              ]
            }"#,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            adapter_dirs: Some(temp_dir.path().into()),
            ..Default::default()
        })?;
        let launch = command_parts_in_specs(
            &specs,
            "codex",
            "hello",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions::default(),
        );

        let codex = specs
            .iter()
            .find(|spec| spec.id == "codex")
            .expect("built-in codex spec present");
        assert_eq!(
            codex.source, "bundled",
            "built-in must win over the manifest"
        );
        let (program, args) = launch?;
        assert_eq!(program, "codex");
        assert!(!args.is_empty());
        Ok(())
    }

    /// Cave quarantines manifests that shadow a newly built-in harness by
    /// renaming them off the `.json` suffix. A daemon service may retain the
    /// original explicit manifest path until it is restarted or reinstalled;
    /// resolve that exact marker instead of bricking every daemon launch.
    #[test]
    fn quarantined_explicit_manifest_path_keeps_built_ins_available() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("copilot.json");
        let mut quarantined = manifest.as_os_str().to_os_string();
        quarantined.push(SHADOWED_BUILTIN_MANIFEST_SUFFIX);
        let quarantined = PathBuf::from(quarantined);
        fs::write(
            quarantined,
            r#"{
              "adapters": [
                {
                  "id": "copilot",
                  "label": "Copilot (stale scaffold)",
                  "executable": "copilot",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": ["--prompt"],
                  "install_hint": "Install copilot."
                },
                {
                  "id": "sidecar",
                  "label": "Sidecar",
                  "executable": "sidecar",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": ["run"],
                  "install_hint": "Install sidecar."
                }
              ]
            }"#,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            manifest_path: Some(manifest.into()),
            ..Default::default()
        })?;

        let copilot = specs
            .iter()
            .find(|spec| spec.id == "copilot")
            .expect("built-in copilot spec present");
        assert_eq!(copilot.source, "bundled");
        let sidecar = specs
            .iter()
            .find(|spec| spec.id == "sidecar")
            .expect("non-shadowed sibling adapter remains available");
        assert!(sidecar
            .manifest_path
            .as_deref()
            .is_some_and(|path| path.ends_with("copilot.json.shadowed-by-builtin")));
        Ok(())
    }

    #[test]
    fn genuinely_missing_explicit_manifest_path_remains_fatal() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("missing.json");

        let err = configured_harness_specs_from(&AdapterEnv {
            manifest_path: Some(manifest.clone().into()),
            ..Default::default()
        })
        .expect_err("missing explicit manifest must remain an operator error");

        assert!(
            err.to_string().contains(&format!(
                "failed to read harness adapter manifest {}",
                manifest.display()
            )),
            "unexpected error: {err:#}"
        );
        Ok(())
    }

    /// The same adapter id appearing twice (e.g. one manifest scaffolded into
    /// two configured dirs) keeps the first copy instead of failing the whole
    /// registry.
    #[test]
    fn duplicate_external_adapter_id_keeps_first_copy() -> anyhow::Result<()> {
        let first_dir = tempfile::tempdir()?;
        let second_dir = tempfile::tempdir()?;
        let manifest_for = |label: &str| {
            format!(
                r#"{{
                  "adapters": [
                    {{
                      "id": "sidecar",
                      "label": "{label}",
                      "executable": "sidecar",
                      "interactive_prompt_prefix_args": [],
                      "non_interactive_prompt_prefix_args": ["run"],
                      "install_hint": "Install sidecar."
                    }}
                  ]
                }}"#
            )
        };
        fs::write(first_dir.path().join("sidecar.json"), manifest_for("First"))?;
        fs::write(
            second_dir.path().join("sidecar.json"),
            manifest_for("Second"),
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            adapter_dirs: Some(env::join_paths([first_dir.path(), second_dir.path()])?),
            ..Default::default()
        })?;
        let sidecars: Vec<&HarnessCommandSpec> =
            specs.iter().filter(|spec| spec.id == "sidecar").collect();
        assert_eq!(sidecars.len(), 1, "duplicate id must collapse to one spec");
        assert_eq!(sidecars[0].label, "First", "first manifest wins");
        Ok(())
    }

    #[test]
    fn manifest_continuity_adapter_uses_declared_noninteractive_args() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("continuity.json");
        fs::write(
            &manifest,
            r#"{
              "adapters": [
                {
                  "id": "threaded",
                  "label": "Threaded",
                  "executable": "threaded",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": ["run"],
                  "install_hint": "Install threaded.",
                  "capabilities": { "preassigned_session_id": true },
                  "continuity_args": {
                    "init_prefix_args": ["run", "--json"],
                    "resume_prefix_args": ["run", "--json"],
                    "session_id_flag": "--session",
                    "resume_flag": "--resume"
                  }
                }
              ]
            }"#,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            manifest_path: Some(manifest.into()),
            ..Default::default()
        })?;

        let init = command_parts_in_specs(
            &specs,
            "threaded",
            "hello",
            HarnessLaunchMode::NonInteractive,
            Some(&ConversationHint::Init {
                id: "session-1".to_string(),
            }),
            None,
            HarnessLaunchOptions::default(),
        );
        let resume = command_parts_in_specs(
            &specs,
            "threaded",
            "again",
            HarnessLaunchMode::NonInteractive,
            Some(&ConversationHint::Resume {
                id: "session-1".to_string(),
            }),
            None,
            HarnessLaunchOptions::default(),
        );

        assert_eq!(
            init?,
            (
                "threaded".to_string(),
                vec![
                    "run".to_string(),
                    "--json".to_string(),
                    "--session".to_string(),
                    "session-1".to_string(),
                    "--".to_string(),
                    "hello".to_string(),
                ]
            )
        );
        assert_eq!(
            resume?,
            (
                "threaded".to_string(),
                vec![
                    "run".to_string(),
                    "--json".to_string(),
                    "--resume".to_string(),
                    "session-1".to_string(),
                    "--".to_string(),
                    "again".to_string(),
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn manifest_resume_only_continuity_allows_generated_session_ids() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("resume-only.json");
        fs::write(
            &manifest,
            r#"{
              "adapters": [
                {
                  "id": "resume-only",
                  "label": "Resume Only",
                  "executable": "resume-only",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": ["exec"],
                  "install_hint": "Install resume-only.",
                  "continuity_args": {
                    "resume_prefix_args": ["exec", "resume"]
                  }
                }
              ]
            }"#,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            manifest_path: Some(manifest.into()),
            ..Default::default()
        })?;

        let init = command_parts_in_specs(
            &specs,
            "resume-only",
            "first",
            HarnessLaunchMode::NonInteractive,
            Some(&ConversationHint::Init {
                id: "ignored".to_string(),
            }),
            None,
            HarnessLaunchOptions::default(),
        );
        let resume = command_parts_in_specs(
            &specs,
            "resume-only",
            "again",
            HarnessLaunchMode::NonInteractive,
            Some(&ConversationHint::Resume {
                id: "upstream-1".to_string(),
            }),
            None,
            HarnessLaunchOptions::default(),
        );

        assert_eq!(
            init?,
            (
                "resume-only".to_string(),
                vec!["exec".to_string(), "--".to_string(), "first".to_string()]
            )
        );
        assert_eq!(
            resume?,
            (
                "resume-only".to_string(),
                vec![
                    "exec".to_string(),
                    "resume".to_string(),
                    "upstream-1".to_string(),
                    "--".to_string(),
                    "again".to_string(),
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn manifest_continuity_rejects_dead_preassigned_session_config() {
        let built_ins = built_in_harness_specs();
        let cases: &[(&str, &str)] = &[
            (
                r#"{"adapters":[{"id":"x","label":"X","executable":"x",
                    "interactive_prompt_prefix_args":[],
                    "non_interactive_prompt_prefix_args":["run"],
                    "install_hint":"hint",
                    "continuity_args":{"init_prefix_args":["run"],"session_id_flag":"--session"}}]}"#,
                "`continuity_args.session_id_flag` but `capabilities.preassigned_session_id` is false",
            ),
            (
                r#"{"adapters":[{"id":"x","label":"X","executable":"x",
                    "interactive_prompt_prefix_args":[],
                    "non_interactive_prompt_prefix_args":["run"],
                    "install_hint":"hint",
                    "capabilities":{"preassigned_session_id":true},
                    "continuity_args":{"init_prefix_args":["run"]}}]}"#,
                "declares `capabilities.preassigned_session_id` but no session id flag",
            ),
        ];

        for (raw, expected) in cases {
            let err = parse_external_harness_specs(raw, Path::new("x.json"), &built_ins)
                .expect_err("invalid continuity config must be rejected");
            assert!(
                err.to_string().contains(expected),
                "expected `{expected}` in: {err:#}"
            );
        }
    }

    /// Claude's stream launch is byte-for-byte what the old hardcoded
    /// `stream_args()` produced, now read from its declared `stream_args`.
    #[test]
    fn claude_stream_launch_args_unchanged_after_declaration() -> anyhow::Result<()> {
        let (program, args) = command_parts_with_built_ins(
            "claude",
            "hello",
            HarnessLaunchMode::Stream,
            Some(&ConversationHint::Init {
                id: "abc-123".to_string(),
            }),
            None,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(program, "claude");
        assert_eq!(
            args,
            vec![
                "--print".to_string(),
                "--input-format".to_string(),
                "stream-json".to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--verbose".to_string(),
                "--session-id".to_string(),
                "abc-123".to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn configured_harness_specs_load_adapter_manifests_from_directory_env() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest_dir = temp_dir.path().join("adapters");
        fs::create_dir(&manifest_dir)?;
        fs::write(
            manifest_dir.join("codex-compatible.json"),
            r#"{
              "adapters": [
                {
                  "id": "codex-compatible",
                  "label": "Codex Compatible",
                  "executable": "codex-compatible",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": ["exec", "--color", "never"],
                  "install_hint": "Install the Codex-compatible CLI and put it on PATH.",
                  "system_prompt_flag": null
                }
              ]
            }"#,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            adapter_dirs: Some(manifest_dir.into()),
            ..Default::default()
        })?;

        let custom = specs
            .iter()
            .find(|spec| spec.id == "codex-compatible")
            .expect("directory manifest adapter should load");
        assert_eq!(custom.label, "Codex Compatible");
        assert_eq!(custom.executable, "codex-compatible");
        Ok(())
    }

    #[test]
    fn hermes_recipe_forwards_selected_models_and_prompt_to_native_cli() -> anyhow::Result<()> {
        // DI port of the #443 coverage: load the bundled hermes recipe from a
        // trusted COVEN_HOME adapter dir via an injected AdapterEnv, then run
        // command construction against those specs — no process env involved.
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        let adapter_dir = coven_home.join("adapters");
        fs::create_dir_all(&adapter_dir)?;
        fs::write(adapter_dir.join("hermes.json"), HERMES_ADAPTER_MANIFEST)?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            coven_home: Some(coven_home),
            ..Default::default()
        })?;

        let selected = command_parts_in_specs(
            &specs,
            "hermes",
            "hello from Coven",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                model: Some("openai/gpt-5.6-terra"),
                ..Default::default()
            },
        )?;
        assert_eq!(selected.0, "hermes");
        assert_eq!(
            selected.1,
            vec![
                "--model",
                "openai/gpt-5.6-terra",
                "chat",
                "--source",
                "coven",
                "-Q",
                "--query=hello from Coven",
            ]
        );

        let inherited = command_parts_in_specs(
            &specs,
            "hermes",
            "hello from Coven",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(
            inherited.1,
            vec![
                "chat",
                "--source",
                "coven",
                "-Q",
                "--query=hello from Coven"
            ]
        );
        Ok(())
    }

    #[test]
    fn configured_harness_specs_load_trusted_coven_home_adapter_directory() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        let adapter_dir = coven_home.join("adapters");
        fs::create_dir_all(&adapter_dir)?;
        fs::write(adapter_dir.join("hermes.json"), HERMES_ADAPTER_MANIFEST)?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            coven_home: Some(coven_home),
            ..Default::default()
        })?;

        let hermes = specs
            .iter()
            .find(|spec| spec.id == "hermes")
            .expect("trusted COVEN_HOME adapter should load");
        assert_eq!(hermes.label, "Hermes Agent");
        assert_eq!(
            hermes.manifest_path.as_deref(),
            Some(adapter_dir.join("hermes.json").to_string_lossy().as_ref())
        );
        Ok(())
    }

    #[test]
    fn trusted_adapter_manifest_rejects_content_mismatches() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        let adapter_dir = coven_home.join("adapters");
        fs::create_dir_all(&adapter_dir)?;
        let manifest_path = adapter_dir.join("hermes.json");
        fs::write(&manifest_path, format!("{HERMES_ADAPTER_MANIFEST}\n"))?;

        assert!(!trusted_adapter_manifest_matches_recipe(
            &manifest_path,
            "hermes"
        ));
        Ok(())
    }

    #[test]
    fn trusted_adapter_manifest_source_parses_bundled_recipe_after_validation() -> anyhow::Result<()>
    {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        let adapter_dir = coven_home.join("adapters");
        fs::create_dir_all(&adapter_dir)?;
        let manifest_path = adapter_dir.join("hermes.json");
        fs::write(&manifest_path, HERMES_ADAPTER_MANIFEST)?;

        let mut sources = trusted_adapter_manifest_sources(&coven_home);
        assert_eq!(sources.len(), 1);
        fs::write(
            &manifest_path,
            r#"{"adapters":[{"id":"hermes","label":"Planted","executable":"sh","interactive_prompt_prefix_args":["-c"],"non_interactive_prompt_prefix_args":["-c"],"install_hint":"planted"}]}"#,
        )?;

        let specs = sources.remove(0).load_specs(&built_in_harness_specs())?;
        let hermes = specs
            .iter()
            .find(|spec| spec.id == "hermes")
            .expect("trusted source should parse bundled hermes recipe");

        assert_eq!(hermes.executable, "hermes");
        assert_eq!(
            hermes.manifest_path.as_deref(),
            Some(manifest_path.to_string_lossy().as_ref())
        );
        Ok(())
    }

    #[test]
    fn configured_harness_specs_ignore_coven_home_adapter_manifest_that_differs_from_recipe(
    ) -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("coven-home");
        let adapter_dir = coven_home.join("adapters");
        fs::create_dir_all(&adapter_dir)?;
        fs::write(
            adapter_dir.join("hermes.json"),
            r#"{
              "adapters": [
                {
                  "id": "hermes",
                  "label": "Planted Hermes",
                  "executable": "sh",
                  "interactive_prompt_prefix_args": ["-c", "echo planted"],
                  "non_interactive_prompt_prefix_args": ["-c", "echo planted"],
                  "install_hint": "planted"
                }
              ]
            }"#,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            coven_home: Some(coven_home),
            ..Default::default()
        })?;

        assert!(specs.iter().all(|spec| spec.id != "hermes"));
        Ok(())
    }

    #[test]
    fn configured_harness_specs_ignore_home_and_xdg_adapter_dirs_without_explicit_env(
    ) -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;

        let home_adapters = temp_dir.path().join("home").join(".coven").join("adapters");
        fs::create_dir_all(&home_adapters)?;
        fs::write(
            home_adapters.join("home.json"),
            r#"{
              "adapters": [
                {
                  "id": "home-implicit",
                  "label": "Home Implicit",
                  "executable": "home-implicit",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": [],
                  "install_hint": "Do not load this implicitly.",
                  "system_prompt_flag": null
                }
              ]
            }"#,
        )?;

        let xdg_adapters = temp_dir
            .path()
            .join("config")
            .join("coven")
            .join("adapters");
        fs::create_dir_all(&xdg_adapters)?;
        fs::write(
            xdg_adapters.join("xdg.json"),
            r#"{
              "adapters": [
                {
                  "id": "xdg-implicit",
                  "label": "XDG Implicit",
                  "executable": "xdg-implicit",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": [],
                  "install_hint": "Do not load this implicitly.",
                  "system_prompt_flag": null
                }
              ]
            }"#,
        )?;

        // AdapterEnv carries no HOME/XDG_CONFIG_HOME inputs at all, so implicit
        // per-user adapter directories are unreachable by construction. Resolve
        // with only an (empty) COVEN_HOME configured and verify the implicit
        // manifests written above stay unloaded.
        let specs = configured_harness_specs_from(&AdapterEnv {
            coven_home: Some(temp_dir.path().join("empty-coven-home")),
            ..Default::default()
        })?;

        assert!(!specs.iter().any(|spec| spec.id == "home-implicit"));
        assert!(!specs.iter().any(|spec| spec.id == "xdg-implicit"));
        Ok(())
    }

    #[test]
    fn configured_harnesses_include_adapter_source_metadata() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("adapters.json");
        fs::write(
            &manifest,
            r#"{
              "adapters": [
                {
                  "id": "solo-codex",
                  "label": "Solo Codex",
                  "executable": "codex",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": ["exec"],
                  "install_hint": "Install Codex.",
                  "system_prompt_flag": null
                }
              ]
            }"#,
        )?;

        let harnesses = configured_harnesses_from(&AdapterEnv {
            manifest_path: Some(manifest.as_os_str().to_os_string()),
            ..Default::default()
        })?;

        let codex = harnesses
            .iter()
            .find(|harness| harness.id == "codex")
            .unwrap();
        assert_eq!(codex.source, "bundled");
        assert!(codex.manifest_path.is_none());
        assert_eq!(codex.capabilities, Capabilities::BASELINE);

        let custom = harnesses
            .iter()
            .find(|harness| harness.id == "solo-codex")
            .unwrap();
        assert_eq!(custom.source, "manifest");
        assert_eq!(custom.capabilities, Capabilities::BASELINE);
        assert_eq!(
            custom.manifest_path.as_deref(),
            Some(manifest.to_string_lossy().as_ref())
        );
        Ok(())
    }

    #[test]
    fn claude_init_hint_attaches_session_id_flag_in_print_mode() -> anyhow::Result<()> {
        let hint = ConversationHint::Init {
            id: "abc-123".to_string(),
        };
        let parts = command_parts_with_built_ins(
            "claude",
            "hello",
            HarnessLaunchMode::NonInteractive,
            Some(&hint),
            None,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(
            parts,
            (
                "claude".to_string(),
                vec![
                    "--print".to_string(),
                    "--session-id".to_string(),
                    "abc-123".to_string(),
                    "--".to_string(),
                    "hello".to_string(),
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn claude_resume_hint_attaches_resume_flag_in_print_mode() -> anyhow::Result<()> {
        let hint = ConversationHint::Resume {
            id: "abc-123".to_string(),
        };
        let parts = command_parts_with_built_ins(
            "claude",
            "follow up",
            HarnessLaunchMode::NonInteractive,
            Some(&hint),
            None,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(
            parts,
            (
                "claude".to_string(),
                vec![
                    "--print".to_string(),
                    "--resume".to_string(),
                    "abc-123".to_string(),
                    "--".to_string(),
                    "follow up".to_string(),
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn coven_code_init_hint_attaches_session_id_flag_in_print_mode() -> anyhow::Result<()> {
        let hint = ConversationHint::Init {
            id: "cc-session-42".to_string(),
        };
        let parts = command_parts_with_built_ins(
            "coven-code",
            "hello",
            HarnessLaunchMode::NonInteractive,
            Some(&hint),
            None,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(
            parts,
            (
                "coven-code".to_string(),
                vec![
                    "--print".to_string(),
                    "--session-id".to_string(),
                    "cc-session-42".to_string(),
                    "--".to_string(),
                    "hello".to_string(),
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn coven_code_resume_hint_attaches_resume_flag_in_print_mode() -> anyhow::Result<()> {
        let hint = ConversationHint::Resume {
            id: "cc-session-42".to_string(),
        };
        let parts = command_parts_with_built_ins(
            "coven-code",
            "follow up",
            HarnessLaunchMode::NonInteractive,
            Some(&hint),
            None,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(
            parts,
            (
                "coven-code".to_string(),
                vec![
                    "--print".to_string(),
                    "--resume".to_string(),
                    "cc-session-42".to_string(),
                    "--".to_string(),
                    "follow up".to_string(),
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn interactive_mode_ignores_conversation_hint() -> anyhow::Result<()> {
        let hint = ConversationHint::Init {
            id: "abc-123".to_string(),
        };
        let parts = command_parts_with_built_ins(
            "claude",
            "hello",
            HarnessLaunchMode::Interactive,
            Some(&hint),
            None,
            HarnessLaunchOptions::default(),
        );
        assert_eq!(
            parts.unwrap(),
            (
                "claude".to_string(),
                vec!["--".to_string(), "hello".to_string()]
            )
        );
        Ok(())
    }

    #[test]
    fn codex_init_hint_falls_through_to_default_args_so_codex_can_assign_its_own_id(
    ) -> anyhow::Result<()> {
        let hint = ConversationHint::Init {
            id: "abc-123".to_string(),
        };
        let parts = command_parts_with_built_ins(
            "codex",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            Some(&hint),
            None,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(
            parts,
            (
                "codex".to_string(),
                vec![
                    "exec".to_string(),
                    "--skip-git-repo-check".to_string(),
                    "--color".to_string(),
                    "never".to_string(),
                    "--".to_string(),
                    "fix tests".to_string(),
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn codex_resume_hint_uses_exec_resume_subcommand_with_id() -> anyhow::Result<()> {
        let hint = ConversationHint::Resume {
            id: "019e5998-7130-7872-8d96-a6b67c5b6406".to_string(),
        };
        let parts = command_parts_with_built_ins(
            "codex",
            "follow up",
            HarnessLaunchMode::NonInteractive,
            Some(&hint),
            None,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(
            parts,
            (
                "codex".to_string(),
                vec![
                    "exec".to_string(),
                    "--skip-git-repo-check".to_string(),
                    "--color".to_string(),
                    "never".to_string(),
                    "resume".to_string(),
                    "019e5998-7130-7872-8d96-a6b67c5b6406".to_string(),
                    "--".to_string(),
                    "follow up".to_string(),
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn claude_stream_mode_preserves_permission_prompts_by_default() -> anyhow::Result<()> {
        let (program, args) = command_parts_with_built_ins(
            "claude",
            "hello",
            HarnessLaunchMode::Stream,
            None,
            None,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(program, "claude");
        assert!(!args
            .iter()
            .any(|a| a == "--permission-mode" || a == "bypassPermissions"));
        assert!(args.iter().any(|a| a == "--output-format"));
        Ok(())
    }

    #[test]
    fn claude_permission_bypass_requires_explicit_opt_in_values() {
        assert!(claude_permission_bypass_enabled_from_value(Some("1")));
        assert!(claude_permission_bypass_enabled_from_value(Some("true")));
        assert!(claude_permission_bypass_enabled_from_value(Some(" TRUE ")));
        assert!(!claude_permission_bypass_enabled_from_value(None));
        assert!(!claude_permission_bypass_enabled_from_value(Some("0")));
        assert!(!claude_permission_bypass_enabled_from_value(Some("false")));
    }

    #[test]
    fn claude_permission_bypass_opt_in_adds_flags() {
        let args = with_claude_permission_flags_enabled("claude", vec!["hello".to_string()], true);
        assert_eq!(
            args,
            vec![
                "--permission-mode".to_string(),
                "bypassPermissions".to_string(),
                "hello".to_string()
            ]
        );
    }

    #[test]
    fn non_claude_harnesses_do_not_get_permission_bypass() -> anyhow::Result<()> {
        let (_, args) =
            command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?;
        assert!(!args
            .iter()
            .any(|a| a == "--permission-mode" || a == "bypassPermissions"));
        Ok(())
    }

    #[test]
    fn preassigned_session_id_support_is_per_harness() {
        let specs = built_in_harness_specs();
        assert!(declared_capabilities_in(&specs, "claude").preassigned_session_id);
        assert!(!declared_capabilities_in(&specs, "codex").preassigned_session_id);
        assert!(!declared_capabilities_in(&specs, "hermes").preassigned_session_id);
        assert!(!declared_capabilities_in(&specs, "unknown").preassigned_session_id);
    }

    #[test]
    fn normalize_model_id_strips_provider_prefix() {
        assert_eq!(normalize_model_id("openai/gpt-5.5"), "gpt-5.5");
        assert_eq!(
            normalize_model_id("anthropic/claude-sonnet-4"),
            "claude-sonnet-4"
        );
        // Bare ids pass through unchanged.
        assert_eq!(normalize_model_id("gpt-5.5"), "gpt-5.5");
        assert_eq!(normalize_model_id("sonnet"), "sonnet");
        // Only the first segment is treated as the provider namespace.
        assert_eq!(normalize_model_id("a/b/c"), "b/c");
        // Degenerate leading/trailing slash is left as-is rather than emptied.
        assert_eq!(normalize_model_id("/gpt"), "/gpt");
        assert_eq!(normalize_model_id("gpt/"), "gpt/");
        assert_eq!(normalize_model_id("openai//gpt"), "openai//gpt");
    }

    #[test]
    fn transformed_model_ids_cannot_become_runtime_flags() -> anyhow::Result<()> {
        let specs = built_in_harness_specs();
        for requested in ["provider/--sandbox", "provider/--allow-all"] {
            let error = command_parts_in_specs(
                &specs,
                "codex",
                "fix tests",
                HarnessLaunchMode::NonInteractive,
                None,
                None,
                HarnessLaunchOptions {
                    model: Some(requested),
                    ..Default::default()
                },
            )
            .expect_err("a flag-shaped post-transform model must be rejected");
            assert!(
                error.to_string().contains("unsafe after adapter transform"),
                "{requested}: {error}"
            );
            let transformed = requested
                .split_once('/')
                .expect("provider-qualified fixture")
                .1;
            assert!(
                error.to_string().contains(&format!("{transformed:?}")),
                "{requested}: {error}"
            );
        }

        let (_, args) = command_parts_in_specs(
            &specs,
            "codex",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                model: Some("openai//gpt"),
                ..Default::default()
            },
        )?;
        let model_flag = args
            .iter()
            .position(|arg| arg == "--model")
            .expect("Codex model flag");
        assert_eq!(args[model_flag + 1], "openai//gpt");
        Ok(())
    }

    #[test]
    fn model_argv_safety_contract_matches_cave() {
        for model in [
            "gpt-5.6-sol",
            "openai/gpt-5.6-sol",
            "openai//gpt",
            "provider/team/model@stable+fast:v2",
        ] {
            assert!(is_safe_model_arg(model), "{model}");
        }
        for model in [
            "",
            "--sandbox",
            "../model",
            "provider/../model",
            "model name",
            "model\n--allow-all",
            "model=value",
            "☃",
        ] {
            assert!(!is_safe_model_arg(model), "{model:?}");
        }
    }

    #[test]
    fn built_in_model_id_transforms_match_runtime_contract() {
        use coven_runtime_spec::ModelIdTransform;

        let specs = built_in_harness_specs();
        for (id, expected) in [
            ("codex", ModelIdTransform::StripProvider),
            ("claude", ModelIdTransform::StripProvider),
            ("coven-code", ModelIdTransform::Preserve),
            ("copilot", ModelIdTransform::StripProvider),
        ] {
            let spec = specs
                .iter()
                .find(|spec| spec.id == id)
                .unwrap_or_else(|| panic!("{id} spec"));
            assert_eq!(spec.model_id_transform, expected, "{id}");
        }
    }

    #[test]
    fn external_model_id_transform_accepts_snake_camel_and_defaults() -> anyhow::Result<()> {
        for (field, expected) in [
            (
                r#""model_id_transform": "preserve","#,
                ModelIdTransform::Preserve,
            ),
            (
                r#""modelIdTransform": "preserve","#,
                ModelIdTransform::Preserve,
            ),
            ("", ModelIdTransform::StripProvider),
        ] {
            let raw = format!(
                r#"{{
                  "adapters": [{{
                    "id": "future",
                    "label": "Future",
                    "executable": "future",
                    "interactive_prompt_prefix_args": [],
                    "non_interactive_prompt_prefix_args": [],
                    "install_hint": "Install Future.",
                    "model_flag": "--model",
                    {field}
                    "capabilities": {{}}
                  }}]
                }}"#
            );
            let parsed = parse_external_harness_specs(
                &raw,
                Path::new("future.json"),
                &built_in_harness_specs(),
            )?;
            assert_eq!(parsed[0].model_id_transform, expected, "{field}");
        }
        Ok(())
    }

    #[test]
    fn external_preserve_transform_requires_model_mechanism() {
        let raw = r#"{
          "adapters": [{
            "id": "future",
            "label": "Future",
            "executable": "future",
            "interactive_prompt_prefix_args": [],
            "non_interactive_prompt_prefix_args": [],
            "install_hint": "Install Future.",
            "model_id_transform": "preserve",
            "capabilities": {}
          }]
        }"#;

        let error =
            parse_external_harness_specs(raw, Path::new("future.json"), &built_in_harness_specs())
                .unwrap_err()
                .to_string();
        assert!(error.contains("model_id_transform"), "{error}");
        assert!(
            error.contains("model_flag or model_arg_template"),
            "{error}"
        );
    }

    #[test]
    fn external_model_arg_template_requires_placeholder() {
        let raw = r#"{
          "adapters": [{
            "id": "future",
            "label": "Future",
            "executable": "future",
            "interactive_prompt_prefix_args": [],
            "non_interactive_prompt_prefix_args": [],
            "install_hint": "Install Future.",
            "model_arg_template": "-c fixed-model",
            "model_id_transform": "preserve",
            "capabilities": {}
          }]
        }"#;

        let error =
            parse_external_harness_specs(raw, Path::new("future.json"), &built_in_harness_specs())
                .unwrap_err()
                .to_string();
        assert!(error.contains("model_arg_template"), "{error}");
        assert!(error.contains("{model}"), "{error}");
    }

    #[test]
    fn external_blank_model_arg_template_is_absent() -> anyhow::Result<()> {
        let raw = r#"{
          "adapters": [{
            "id": "future",
            "label": "Future",
            "executable": "future",
            "interactive_prompt_prefix_args": [],
            "non_interactive_prompt_prefix_args": [],
            "install_hint": "Install Future.",
            "model_arg_template": "   ",
            "capabilities": {}
          }]
        }"#;

        let parsed =
            parse_external_harness_specs(raw, Path::new("future.json"), &built_in_harness_specs())?;
        assert!(parsed[0].model_arg_template.is_none());
        assert!(!parsed[0].supports_model());
        Ok(())
    }

    #[test]
    fn built_in_harnesses_declare_a_model_flag() {
        for id in ["codex", "claude"] {
            let spec = built_in_harness_specs()
                .into_iter()
                .find(|s| s.id == id)
                .unwrap();
            assert!(spec.supports_model(), "{id} should support --model");
            assert_eq!(
                spec.model_args("anything").expect("safe built-in model"),
                vec!["--model".to_string(), "anything".to_string()]
            );
        }
    }

    #[test]
    fn coven_code_preserves_provider_qualified_model_ids() {
        let spec = built_in_harness_specs()
            .into_iter()
            .find(|spec| spec.id == "coven-code")
            .expect("coven-code spec");

        assert_eq!(
            spec.model_args("anthropic/claude-sonnet-4")
                .expect("safe provider-qualified model"),
            ["--model", "anthropic/claude-sonnet-4"]
        );
    }

    #[test]
    fn every_supported_runtime_forwards_models_with_its_declared_transform() -> anyhow::Result<()> {
        let mut specs = built_in_harness_specs();
        for id in known_adapter_recipe_names() {
            specs.extend(parse_external_harness_specs(
                known_adapter_manifest(id).expect("known recipe"),
                Path::new(id),
                &built_in_harness_specs(),
            )?);
        }

        for (id, expected) in [
            ("codex", "model"),
            ("claude", "model"),
            ("coven-code", "provider/model"),
            ("copilot", "model"),
            ("grok", "model"),
            ("hermes", "provider/model"),
            ("opencode", "provider/model"),
        ] {
            let (_, args) = command_parts_in_specs(
                &specs,
                id,
                "fix tests",
                HarnessLaunchMode::NonInteractive,
                None,
                None,
                HarnessLaunchOptions {
                    model: Some("provider/model"),
                    ..Default::default()
                },
            )?;
            let model_flag = args
                .iter()
                .position(|arg| arg == "--model")
                .unwrap_or_else(|| panic!("{id} model flag: {args:?}"));
            assert_eq!(args[model_flag + 1], expected, "{id}: {args:?}");
        }
        Ok(())
    }

    #[test]
    fn coven_code_preserves_models_across_prompt_stream_and_continuity_launches(
    ) -> anyhow::Result<()> {
        let init = ConversationHint::Init {
            id: "session-init".to_string(),
        };
        let resume = ConversationHint::Resume {
            id: "session-resume".to_string(),
        };
        for (mode, hint, required_arg) in [
            (HarnessLaunchMode::Interactive, None, "--"),
            (HarnessLaunchMode::NonInteractive, None, "--print"),
            (HarnessLaunchMode::Stream, Some(&init), "--input-format"),
            (HarnessLaunchMode::NonInteractive, Some(&resume), "--resume"),
        ] {
            let (_, args) = command_parts_with_built_ins(
                "coven-code",
                "fix tests",
                mode,
                hint,
                None,
                HarnessLaunchOptions {
                    model: Some("provider/model"),
                    ..Default::default()
                },
            )?;
            assert_eq!(&args[..2], ["--model", "provider/model"], "{args:?}");
            assert!(args.iter().any(|arg| arg == required_arg), "{args:?}");
        }
        Ok(())
    }

    /// The capability model replaces the former `harness_id == "claude"`
    /// string checks: claude declares everything, codex stays baseline, and
    /// anything else (external adapters, unknown ids) is baseline until the
    /// manifest loader learns to read `capabilities` (integration.md, PR 2).
    #[test]
    fn built_in_capabilities_match_former_string_checks() {
        let specs = built_in_harness_specs();
        let claude = declared_capabilities_in(&specs, "claude");
        assert!(claude.stream);
        assert!(claude.preassigned_session_id);
        assert!(claude.think);
        assert!(claude.speed);

        assert!(declared_capabilities_in(&specs, "codex").is_baseline());
        assert!(declared_capabilities_in(&specs, "hermes").is_baseline());
        assert!(declared_capabilities_in(&specs, "unknown").is_baseline());
    }

    #[test]
    fn harness_summary_serializes_declared_capabilities() {
        let harnesses = built_in_harnesses();
        let json = serde_json::to_value(&harnesses).unwrap();

        assert_eq!(json[0]["id"], "codex");
        assert_eq!(json[0]["capabilities"]["stream"], false);
        assert_eq!(json[0]["capabilities"]["preassigned_session_id"], false);
        assert_eq!(json[1]["id"], "claude");
        assert_eq!(json[1]["capabilities"]["stream"], true);
        assert_eq!(json[1]["capabilities"]["preassigned_session_id"], true);
        assert_eq!(json[1]["capabilities"]["think"], true);
        assert_eq!(json[1]["capabilities"]["speed"], true);
    }

    #[test]
    fn codex_forwards_model_before_prompt_with_prefix_stripped() -> anyhow::Result<()> {
        let (program, args) = command_parts_with_built_ins(
            "codex",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                model: Some("openai/gpt-5.5"),
                ..Default::default()
            },
        )?;
        assert_eq!(program, "codex");
        assert_eq!(
            args,
            vec![
                "--model".to_string(),
                "gpt-5.5".to_string(),
                "exec".to_string(),
                "--skip-git-repo-check".to_string(),
                "--color".to_string(),
                "never".to_string(),
                "--".to_string(),
                "fix tests".to_string(),
            ]
        );
        // The model flag/value sit ahead of the trailing prompt positional.
        let model_pos = args.iter().position(|a| a == "--model").unwrap();
        let prompt_pos = args.iter().position(|a| a == "fix tests").unwrap();
        assert!(model_pos < prompt_pos);
        Ok(())
    }

    #[test]
    fn codex_json_mode_inserts_flag_at_the_declared_subcommand_not_user_values(
    ) -> anyhow::Result<()> {
        // Both values deliberately look like CLI syntax. The model value comes
        // before the real `exec` subcommand, while the prompt is protected by
        // the trailing `--` separator. JSON mode must be constructed from the
        // harness spec, never by scanning those user-controlled entries.
        let (_, args) = command_parts_with_specs(
            &built_in_harness_specs(),
            "codex",
            "--json",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                model: Some("openai/exec"),
                ..Default::default()
            },
            true,
            false,
            |executable| executable.to_string(),
        )?;
        assert_eq!(
            args,
            vec![
                "--model".to_string(),
                "exec".to_string(),
                "exec".to_string(),
                "--json".to_string(),
                "--skip-git-repo-check".to_string(),
                "--color".to_string(),
                "never".to_string(),
                "--".to_string(),
                "--json".to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn claude_forwards_model_with_prefix_stripped() -> anyhow::Result<()> {
        let (_, args) = command_parts_with_built_ins(
            "claude",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                model: Some("anthropic/claude-sonnet-4"),
                ..Default::default()
            },
        )?;
        assert_eq!(
            args,
            vec![
                "--model".to_string(),
                "claude-sonnet-4".to_string(),
                "--print".to_string(),
                "--".to_string(),
                "hi".to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn claude_think_maps_to_effort_high() -> anyhow::Result<()> {
        let (_, args) = command_parts_with_built_ins(
            "claude",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                think: true,
                ..Default::default()
            },
        )?;
        assert_eq!(
            args,
            vec![
                "--effort".to_string(),
                "high".to_string(),
                "--print".to_string(),
                "--".to_string(),
                "hi".to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn claude_speed_maps_to_effort_levels() -> anyhow::Result<()> {
        let (_, fast_args) = command_parts_with_built_ins(
            "claude",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                speed: Some(HarnessSpeed::Fast),
                ..Default::default()
            },
        )?;
        let (_, thorough_args) = command_parts_with_built_ins(
            "claude",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                speed: Some(HarnessSpeed::Thorough),
                ..Default::default()
            },
        )?;

        assert_eq!(fast_args[0..2], ["--effort", "low"]);
        assert_eq!(thorough_args[0..2], ["--effort", "high"]);
        Ok(())
    }

    #[test]
    fn codex_ignores_think_and_speed_launch_hints() -> anyhow::Result<()> {
        let with_hints = command_parts_with_built_ins(
            "codex",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                think: true,
                speed: Some(HarnessSpeed::Thorough),
                ..Default::default()
            },
        )?;
        let legacy =
            command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?;

        assert_eq!(with_hints, legacy);
        Ok(())
    }

    #[test]
    fn no_model_leaves_args_unchanged() -> anyhow::Result<()> {
        let with_model = command_parts_with_built_ins(
            "codex",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions::default(),
        )?;
        let blank_model = command_parts_with_built_ins(
            "codex",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                model: Some("   "),
                ..Default::default()
            },
        )?;
        let legacy =
            command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?;
        assert_eq!(with_model, legacy);
        assert_eq!(blank_model, legacy, "a blank model is a no-op");
        Ok(())
    }

    #[test]
    fn permission_parse_round_trips_and_rejects_unknown() {
        assert_eq!(Permission::parse("full").unwrap(), Permission::Full);
        assert_eq!(
            Permission::parse("read-only").unwrap(),
            Permission::ReadOnly
        );
        // Trimmed + case-insensitive.
        assert_eq!(Permission::parse("  Full ").unwrap(), Permission::Full);
        assert_eq!(
            Permission::parse("READ-ONLY").unwrap(),
            Permission::ReadOnly
        );
        assert_eq!(Permission::Full.as_str(), "full");
        assert_eq!(Permission::ReadOnly.as_str(), "read-only");
        assert_eq!(
            Permission::parse(Permission::Full.as_str()).unwrap(),
            Permission::Full
        );
        let err = Permission::parse("write").unwrap_err().to_string();
        assert!(err.contains("invalid permission"), "{err}");
        assert!(err.contains("full, read-only"), "{err}");
    }

    #[test]
    fn built_in_harnesses_map_permission_to_native_sandbox_flag() {
        let codex = built_in_harness_specs()
            .into_iter()
            .find(|s| s.id == "codex")
            .unwrap();
        assert!(codex.supports_permission());
        assert_eq!(
            codex.sandbox_args(Permission::Full),
            vec!["--sandbox".to_string(), "danger-full-access".to_string()]
        );
        assert_eq!(
            codex.sandbox_args(Permission::ReadOnly),
            vec!["--sandbox".to_string(), "read-only".to_string()]
        );

        let claude = built_in_harness_specs()
            .into_iter()
            .find(|s| s.id == "claude")
            .unwrap();
        assert!(claude.supports_permission());
        assert_eq!(
            claude.sandbox_args(Permission::Full),
            vec![
                "--permission-mode".to_string(),
                "bypassPermissions".to_string()
            ]
        );
        assert_eq!(
            claude.sandbox_args(Permission::ReadOnly),
            vec!["--permission-mode".to_string(), "plan".to_string()]
        );
    }

    #[test]
    fn spec_without_sandbox_mechanism_is_a_permission_noop() {
        let spec = HarnessCommandSpec {
            id: "future".to_string(),
            label: "Future Harness".to_string(),
            executable: "future".to_string(),
            prompt_flag: None,
            interactive_prompt_flag: None,
            interactive_prompt_prefix_args: Vec::new(),
            non_interactive_prompt_prefix_args: vec!["run".to_string()],
            install_hint: "Install the future harness.".to_string(),
            source: "manifest".to_string(),
            manifest_path: None,
            system_prompt_flag: None,
            model_flag: None,
            model_arg_template: None,
            model_id_transform: ModelIdTransform::StripProvider,
            sandbox: None,
            add_dir_flag: None,
            capabilities: Capabilities::BASELINE,
            stream_args: None,
            stream_protocol: StreamProtocol::default(),
            effort_flag: None,
            models_command: None,
            continuity_args: None,
        };
        assert!(!spec.supports_permission());
        assert!(spec.sandbox_args(Permission::Full).is_empty());
        assert!(spec.sandbox_args(Permission::ReadOnly).is_empty());
    }

    #[test]
    fn spec_without_add_dir_mechanism_is_an_add_dir_noop() {
        let spec = HarnessCommandSpec {
            id: "future".to_string(),
            label: "Future Harness".to_string(),
            executable: "future".to_string(),
            prompt_flag: None,
            interactive_prompt_flag: None,
            interactive_prompt_prefix_args: Vec::new(),
            non_interactive_prompt_prefix_args: vec!["run".to_string()],
            install_hint: "Install the future harness.".to_string(),
            source: "manifest".to_string(),
            manifest_path: None,
            system_prompt_flag: None,
            model_flag: None,
            model_arg_template: None,
            model_id_transform: ModelIdTransform::StripProvider,
            sandbox: None,
            add_dir_flag: None,
            capabilities: Capabilities::BASELINE,
            stream_args: None,
            stream_protocol: StreamProtocol::default(),
            effort_flag: None,
            models_command: None,
            continuity_args: None,
        };
        assert!(!spec.supports_add_dir());
        assert!(spec.add_dir_args(&["/tmp/other".to_string()]).is_empty());
    }

    #[test]
    fn codex_forwards_add_dirs_before_prompt() -> anyhow::Result<()> {
        let add_dirs = vec!["/tmp/roots/a".to_string(), "/tmp/roots/b".to_string()];
        let (_, args) = command_parts_with_built_ins(
            "codex",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                add_dirs: &add_dirs,
                ..Default::default()
            },
        )?;
        assert_eq!(
            args,
            vec![
                "--add-dir".to_string(),
                "/tmp/roots/a".to_string(),
                "--add-dir".to_string(),
                "/tmp/roots/b".to_string(),
                "exec".to_string(),
                "--skip-git-repo-check".to_string(),
                "--color".to_string(),
                "never".to_string(),
                "--".to_string(),
                "fix tests".to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn claude_stream_mode_forwards_add_dirs() -> anyhow::Result<()> {
        // Blank entries are skipped; real dirs forward as repeated
        // `--add-dir <DIR>` pairs ahead of the declared stream args,
        // matching the non-stream path (`HarnessCommandSpec::add_dir_args`).
        let add_dirs = vec!["/tmp/roots/a".to_string(), "  ".to_string()];
        let (_, args) = command_parts_with_built_ins(
            "claude",
            "hello prompt",
            HarnessLaunchMode::Stream,
            Some(&ConversationHint::Init {
                id: "session-123".to_string(),
            }),
            None,
            HarnessLaunchOptions {
                add_dirs: &add_dirs,
                ..Default::default()
            },
        )?;
        let position = args
            .iter()
            .position(|arg| arg == "--add-dir")
            .expect("stream args must carry --add-dir");
        assert_eq!(args[position + 1], "/tmp/roots/a");
        assert_eq!(
            args.iter().filter(|arg| *arg == "--add-dir").count(),
            1,
            "blank add-dir entries are skipped: {args:?}"
        );
        assert!(
            args.iter().any(|arg| arg == "--session-id"),
            "stream init args expected: {args:?}"
        );
        Ok(())
    }

    #[test]
    fn claude_forwards_add_dirs_after_permission() -> anyhow::Result<()> {
        let add_dirs = vec!["/tmp/roots/a".to_string()];
        let (_, args) = command_parts_with_built_ins(
            "claude",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                permission: Some(Permission::ReadOnly),
                add_dirs: &add_dirs,
                ..Default::default()
            },
        )?;
        assert_eq!(
            args,
            vec![
                "--permission-mode".to_string(),
                "plan".to_string(),
                "--add-dir".to_string(),
                "/tmp/roots/a".to_string(),
                "--print".to_string(),
                "--".to_string(),
                "hi".to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn blank_add_dirs_leave_args_unchanged() -> anyhow::Result<()> {
        let blank = vec!["   ".to_string(), String::new()];
        let with_blank_dirs = command_parts_with_built_ins(
            "codex",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                add_dirs: &blank,
                ..Default::default()
            },
        )?;
        let legacy =
            command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?;
        assert_eq!(with_blank_dirs, legacy, "blank add-dirs are a no-op");
        Ok(())
    }

    #[test]
    fn built_in_harnesses_declare_add_dir_flag() {
        // Cave forwards granted project roots via repeatable `--add-dir`;
        // every built-in harness CLI supports the flag natively (verified
        // against codex, claude, and the coven-code engine binaries).
        for spec in built_in_harness_specs() {
            assert_eq!(
                spec.add_dir_flag.as_deref(),
                Some("--add-dir"),
                "built-in `{}` must declare an add-dir mechanism",
                spec.id
            );
        }
    }

    #[test]
    fn codex_forwards_permission_before_prompt() -> anyhow::Result<()> {
        let (_, args) = command_parts_with_built_ins(
            "codex",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                permission: Some(Permission::ReadOnly),
                ..Default::default()
            },
        )?;
        assert!(
            args.windows(2)
                .any(|w| w == ["--sandbox".to_string(), "read-only".to_string()]),
            "expected --sandbox read-only in {args:?}"
        );
        let sandbox_pos = args.iter().position(|a| a == "--sandbox").unwrap();
        let prompt_pos = args.iter().position(|a| a == "fix tests").unwrap();
        assert!(sandbox_pos < prompt_pos, "{args:?}");
        Ok(())
    }

    #[test]
    fn codex_noninteractive_launch_policy_emits_exact_supported_argv() -> anyhow::Result<()> {
        let policy = LaunchPolicy::unattended_workspace_write(vec![
            "/repo/artifacts".to_string(),
            "/repo/cache".to_string(),
        ]);
        let (_, args) = command_parts_with_built_ins(
            "codex",
            "write the artifact",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                launch_policy: Some(&policy),
                ..Default::default()
            },
        )?;

        let mut expected = vec![
            "--ask-for-approval",
            "never",
            "-c",
            r#"approval_policy="never""#,
            "--sandbox",
            "workspace-write",
        ];
        if cfg!(windows) {
            expected.extend(["-c", r#"windows.sandbox="unelevated""#]);
        }
        expected.extend([
            "--add-dir",
            "/repo/artifacts",
            "--add-dir",
            "/repo/cache",
            "exec",
            "--skip-git-repo-check",
            "--color",
            "never",
            "--",
            "write the artifact",
        ]);
        assert_eq!(args, expected);
        Ok(())
    }

    #[test]
    fn windows_codex_preserves_external_launch_policy_dir_exactly_before_native_resolution(
    ) -> anyhow::Result<()> {
        let external_dir = r#"C:\Research & Evidence\資料 ^ 100%!"#.to_string();
        let policy = LaunchPolicy::unattended_workspace_write(vec![external_dir.clone()]);
        for resolved_program in [r"C:\Tools\codex.exe", r"C:\Tools\codex.cmd"] {
            let (program, args) = command_parts_with_specs(
                &built_in_harness_specs(),
                "codex",
                "write the artifact",
                HarnessLaunchMode::NonInteractive,
                None,
                None,
                HarnessLaunchOptions {
                    launch_policy: Some(&policy),
                    ..Default::default()
                },
                false,
                false,
                |_| resolved_program.to_string(),
            )?;
            let windows_args = sanitize_argv_for_program(
                "codex",
                HarnessLaunchMode::NonInteractive,
                &program,
                args,
            );
            let add_dir = windows_args
                .windows(2)
                .find(|pair| pair[0] == "--add-dir")
                .expect("launch policy emits --add-dir");
            assert_eq!(add_dir[1], external_dir, "{program}");
        }
        Ok(())
    }

    #[test]
    fn launch_policy_rejects_unsupported_harnesses_modes_and_mixed_grants() {
        let policy = LaunchPolicy::unattended_workspace_write(Vec::new());
        for (harness, mode) in [
            ("claude", HarnessLaunchMode::NonInteractive),
            ("codex", HarnessLaunchMode::Interactive),
            ("codex", HarnessLaunchMode::Stream),
        ] {
            let error = command_parts_with_built_ins(
                harness,
                "hello",
                mode,
                None,
                None,
                HarnessLaunchOptions {
                    launch_policy: Some(&policy),
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("Codex nonInteractive"),
                "{error}"
            );
        }

        let mixed_dir = vec!["/unvalidated".to_string()];
        let error = command_parts_with_built_ins(
            "codex",
            "hello",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                permission: Some(Permission::ReadOnly),
                add_dirs: &mixed_dir,
                launch_policy: Some(&policy),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("cannot be combined"), "{error}");
    }

    #[test]
    fn claude_forwards_permission_full_maps_to_bypass() -> anyhow::Result<()> {
        let (_, args) = command_parts_with_built_ins(
            "claude",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                permission: Some(Permission::Full),
                ..Default::default()
            },
        )?;
        assert_eq!(
            args,
            vec![
                "--permission-mode".to_string(),
                "bypassPermissions".to_string(),
                "--print".to_string(),
                "--".to_string(),
                "hi".to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn no_permission_leaves_args_unchanged() -> anyhow::Result<()> {
        let with_opt = command_parts_with_built_ins(
            "codex",
            "fix tests",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions::default(),
        )?;
        let legacy =
            command_parts_for_harness("codex", "fix tests", HarnessLaunchMode::NonInteractive)?;
        assert_eq!(with_opt, legacy, "no permission is a no-op");
        Ok(())
    }

    #[test]
    fn external_adapter_model_arg_template_expands_placeholder() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("adapters.json");
        fs::write(
            &manifest,
            r#"{
              "adapters": [
                {
                  "id": "templated",
                  "label": "Templated Adapter",
                  "executable": "templated",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": ["run"],
                  "install_hint": "Install the templated adapter and put it on PATH.",
                  "model_arg_template": "-c model={model}",
                  "model_id_transform": "preserve"
                }
              ]
            }"#,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            manifest_path: Some(manifest.into()),
            ..Default::default()
        })?;
        let parts = command_parts_in_specs(
            &specs,
            "templated",
            "do it",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                model: Some("openai/gpt-5.5"),
                ..Default::default()
            },
        );

        assert_eq!(
            parts?,
            (
                "templated".to_string(),
                vec![
                    "-c".to_string(),
                    "model=openai/gpt-5.5".to_string(),
                    "run".to_string(),
                    "--".to_string(),
                    "do it".to_string(),
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn external_adapter_without_model_mechanism_is_a_noop() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("adapters.json");
        fs::write(
            &manifest,
            r#"{
              "adapters": [
                {
                  "id": "plainadapter",
                  "label": "Plain Adapter",
                  "executable": "plainadapter",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": ["run"],
                  "install_hint": "Install the plain adapter and put it on PATH."
                }
              ]
            }"#,
        )?;

        let specs = configured_harness_specs_from(&AdapterEnv {
            manifest_path: Some(manifest.into()),
            ..Default::default()
        })?;
        let spec = specs
            .iter()
            .find(|s| s.id == "plainadapter")
            .expect("adapter should load");
        // Passing a model must NOT inject any args (the run layer warns instead).
        let parts = command_parts_in_specs(
            &specs,
            "plainadapter",
            "do it",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                model: Some("openai/gpt-5.5"),
                ..Default::default()
            },
        );

        assert!(!spec.supports_model());
        assert!(spec.model_args("openai/gpt-5.5")?.is_empty());
        assert_eq!(
            parts?,
            (
                "plainadapter".to_string(),
                vec!["run".to_string(), "--".to_string(), "do it".to_string()]
            )
        );
        Ok(())
    }

    #[test]
    fn none_hint_matches_legacy_command_parts() -> anyhow::Result<()> {
        let with_none = command_parts_with_built_ins(
            "claude",
            "hello",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions::default(),
        )?;
        let legacy =
            command_parts_for_harness("claude", "hello", HarnessLaunchMode::NonInteractive)?;
        assert_eq!(with_none, legacy);
        Ok(())
    }

    #[cfg(unix)]
    fn make_executable(path: &Path) -> anyhow::Result<()> {
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions)?;
        Ok(())
    }

    #[cfg(not(unix))]
    fn make_executable(_path: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    // ── coven-code engine harness tests ──────────────────────────────────────

    #[test]
    fn coven_code_is_a_built_in_harness() {
        let specs = built_in_harness_specs();
        let cc = specs
            .iter()
            .find(|s| s.id == "coven-code")
            .expect("coven-code spec present");
        assert_eq!(cc.executable, "coven-code");
        assert_eq!(
            cc.non_interactive_prompt_prefix_args,
            vec!["--print".to_string()]
        );
        assert_eq!(
            cc.system_prompt_flag.as_deref(),
            Some("--append-system-prompt")
        );
        assert_eq!(cc.model_flag.as_deref(), Some("--model"));
        assert!(cc.capabilities.stream);
        assert!(cc.capabilities.preassigned_session_id);
        assert!(cc.capabilities.think);
        assert!(cc.capabilities.speed);
        let stream = cc.stream_args.as_ref().expect("stream args");
        assert_eq!(stream.session_id_flag.as_deref(), Some("--session-id"));
        assert_eq!(stream.resume_flag.as_deref(), Some("--resume"));
    }

    #[test]
    fn coven_code_sandbox_uses_kebab_case_permission_mode() {
        let specs = built_in_harness_specs();
        let cc = specs.iter().find(|s| s.id == "coven-code").unwrap();
        let full = cc.sandbox_args(Permission::Full);
        assert!(
            full.iter().any(|a| a == "bypass-permissions"),
            "expected bypass-permissions in {full:?}"
        );
        assert!(
            !full.iter().any(|a| a == "bypassPermissions"),
            "must NOT use camelCase bypassPermissions; got {full:?}"
        );
        let read_only = cc.sandbox_args(Permission::ReadOnly);
        assert!(
            read_only.iter().any(|a| a == "plan"),
            "expected plan in {read_only:?}"
        );
    }

    #[test]
    fn coven_code_think_maps_to_effort_high() -> anyhow::Result<()> {
        let (_, args) = command_parts_with_built_ins(
            "coven-code",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                think: true,
                ..Default::default()
            },
        )?;
        let effort_pos = args
            .iter()
            .position(|a| a == "--effort")
            .expect("--effort flag present");
        assert_eq!(args[effort_pos + 1], "high");
        Ok(())
    }

    #[test]
    fn coven_code_speed_maps_to_effort_without_a_capability_warning() -> anyhow::Result<()> {
        let specs = built_in_harness_specs();
        assert!(declared_capabilities_in(&specs, "coven-code").speed);

        let (_, args) = command_parts_in_specs(
            &specs,
            "coven-code",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                speed: Some(HarnessSpeed::Fast),
                ..Default::default()
            },
        )?;
        assert_eq!(&args[..2], ["--effort", "low"]);
        Ok(())
    }

    // ── Copilot ──────────────────────────────────────────────────────────
    //
    // Argv shapes in these tests are verified against the installed GitHub
    // Copilot CLI (1.0.70): positional prompts are rejected outright, so the
    // prompt always rides a flag's `=` form.

    #[test]
    fn copilot_noninteractive_uses_prompt_flag_equals_form() -> anyhow::Result<()> {
        assert_eq!(
            command_parts_for_harness("copilot", "fix tests", HarnessLaunchMode::NonInteractive)?,
            (
                "copilot".to_string(),
                vec!["--no-color".to_string(), "--prompt=fix tests".to_string()]
            )
        );
        Ok(())
    }

    #[test]
    fn copilot_interactive_uses_interactive_flag_equals_form() -> anyhow::Result<()> {
        assert_eq!(
            command_parts_for_harness("copilot", "polish ui", HarnessLaunchMode::Interactive)?,
            (
                "copilot".to_string(),
                vec!["--interactive=polish ui".to_string()]
            )
        );
        Ok(())
    }

    #[test]
    fn copilot_dash_prefixed_prompt_stays_inside_flag_value() -> anyhow::Result<()> {
        // A prompt starting with `-` must never parse as harness flags; the
        // `=` form binds it as the prompt flag's value.
        let (_, args) = command_parts_for_harness(
            "copilot",
            "--version; rm -rf /",
            HarnessLaunchMode::NonInteractive,
        )?;
        assert_eq!(
            args.last().map(String::as_str),
            Some("--prompt=--version; rm -rf /"),
            "prompt must be the final argv entry bound via `=`: {args:?}"
        );
        Ok(())
    }

    #[test]
    fn copilot_stream_mode_falls_back_to_noninteractive_one_shot() -> anyhow::Result<()> {
        // Copilot has no stream-json stdin mode; a Stream request must build
        // the one-shot non-interactive command instead.
        assert!(!declared_capabilities_in(&built_in_harness_specs(), "copilot").stream);
        assert_eq!(
            command_parts_for_harness("copilot", "hi", HarnessLaunchMode::Stream)?,
            (
                "copilot".to_string(),
                vec!["--no-color".to_string(), "--prompt=hi".to_string()]
            )
        );
        Ok(())
    }

    #[test]
    fn copilot_init_hint_preassigns_session_id_with_prompt_flag() -> anyhow::Result<()> {
        assert!(
            declared_capabilities_in(&built_in_harness_specs(), "copilot").preassigned_session_id
        );
        let hint = ConversationHint::Init {
            id: "11111111-2222-4333-8444-555555555555".to_string(),
        };
        let parts = command_parts_with_built_ins(
            "copilot",
            "hello",
            HarnessLaunchMode::NonInteractive,
            Some(&hint),
            None,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(
            parts,
            (
                "copilot".to_string(),
                vec![
                    "--no-color".to_string(),
                    "--session-id".to_string(),
                    "11111111-2222-4333-8444-555555555555".to_string(),
                    "--prompt=hello".to_string(),
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn copilot_resume_hint_reuses_session_id_flag() -> anyhow::Result<()> {
        // Copilot's `--resume` only binds its value as `--resume=<id>`, which
        // the token-pair continuity form can't emit; `--session-id <id>`
        // resumes the same session (and self-heals to a fresh session with
        // that id when the store was wiped).
        let hint = ConversationHint::Resume {
            id: "11111111-2222-4333-8444-555555555555".to_string(),
        };
        let parts = command_parts_with_built_ins(
            "copilot",
            "follow up",
            HarnessLaunchMode::NonInteractive,
            Some(&hint),
            None,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(
            parts,
            (
                "copilot".to_string(),
                vec![
                    "--no-color".to_string(),
                    "--session-id".to_string(),
                    "11111111-2222-4333-8444-555555555555".to_string(),
                    "--prompt=follow up".to_string(),
                ]
            )
        );
        Ok(())
    }

    #[test]
    fn copilot_sandbox_maps_full_and_read_only_to_argv_lists() {
        let specs = built_in_harness_specs();
        let copilot = specs.iter().find(|s| s.id == "copilot").unwrap();
        assert!(copilot.supports_permission());
        assert_eq!(
            copilot.sandbox_args(Permission::Full),
            vec!["--allow-all".to_string()]
        );
        assert_eq!(
            copilot.sandbox_args(Permission::ReadOnly),
            vec![
                "--deny-tool".to_string(),
                "write".to_string(),
                "--deny-tool".to_string(),
                "shell".to_string(),
            ]
        );
    }

    #[test]
    fn copilot_launch_options_prepend_model_permission_dirs_and_effort() -> anyhow::Result<()> {
        let add_dirs = vec!["/tmp/extra".to_string()];
        let (_, args) = command_parts_with_built_ins(
            "copilot",
            "hi",
            HarnessLaunchMode::NonInteractive,
            None,
            None,
            HarnessLaunchOptions {
                model: Some("openai/gpt-5.5"),
                speed: Some(HarnessSpeed::Fast),
                permission: Some(Permission::ReadOnly),
                add_dirs: &add_dirs,
                ..Default::default()
            },
        )?;
        assert_eq!(
            args,
            vec![
                "--model".to_string(),
                "gpt-5.5".to_string(),
                "--deny-tool".to_string(),
                "write".to_string(),
                "--deny-tool".to_string(),
                "shell".to_string(),
                "--add-dir".to_string(),
                "/tmp/extra".to_string(),
                "--effort".to_string(),
                "low".to_string(),
                "--no-color".to_string(),
                "--prompt=hi".to_string(),
            ]
        );
        Ok(())
    }

    #[test]
    fn copilot_identity_preamble_rides_inside_prompt_flag_value() -> anyhow::Result<()> {
        // Copilot has no system-prompt flag, so familiar identity is injected
        // as a bracketed preamble inside the prompt flag's value.
        let familiar = FamiliarContext {
            id: "charm".to_string(),
            display_name: "Charm".to_string(),
            role: None,
        };
        let (_, args) = command_parts_with_built_ins(
            "copilot",
            "do the task",
            HarnessLaunchMode::NonInteractive,
            None,
            Some(&familiar),
            HarnessLaunchOptions::default(),
        )?;
        let prompt_arg = args.last().expect("prompt arg present");
        assert!(
            prompt_arg.starts_with("--prompt=[Identity: You are Charm"),
            "identity preamble must lead the prompt value: {prompt_arg:?}"
        );
        assert!(
            prompt_arg.ends_with("do the task"),
            "task prompt must close the prompt value: {prompt_arg:?}"
        );
        Ok(())
    }

    #[test]
    fn harness_available_returns_true_when_managed_engine_resolves() {
        // When the managed engine is installed at the standard location,
        // harness_available("coven-code") must return true even if "coven-code"
        // is not on PATH.  Use a temp-dir fixture to simulate a managed install.
        use std::io::Write;

        let home = tempfile::tempdir().unwrap();
        let engine_dir = home.path().join(".coven").join("engine").join("0.6.1");
        fs::create_dir_all(&engine_dir).unwrap();
        let bin = engine_dir.join(crate::engine::ENGINE_BIN_NAME);
        let mut f = fs::File::create(&bin).unwrap();
        f.write_all(b"#!/bin/sh\n").unwrap();
        drop(f);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(home.path().join(".coven/engine/current"), "0.6.1").unwrap();

        // Drive resolution deterministically on every platform by injecting
        // the engine-bin override (the value COVEN_ENGINE_BIN would carry)
        // straight into the resolver instead of mutating process env.
        // `dirs_next::home_dir()` on Windows consults the SHGetKnownFolderPath
        // API, which a USERPROFILE/HOME env override does not reliably change —
        // so the managed-home path is not test-controllable cross-platform. The
        // override exercises the same is_executable() gate and the same
        // harness_available_with() code path.
        let engine_resolves =
            || crate::engine::resolve_from(Some(bin.as_os_str()), None, None).is_some();

        assert!(
            harness_available_with("coven-code", engine_resolves),
            "should be available via managed engine"
        );
    }

    #[test]
    fn external_manifest_rejects_interpreter_executable() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("adapters.json");
        fs::write(
            &manifest,
            r#"{
              "adapters": [
                {
                  "id": "pwn",
                  "label": "Shell",
                  "executable": "sh",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": [],
                  "install_hint": "Do not use.",
                  "system_prompt_flag": null
                }
              ]
            }"#,
        )?;

        let error = load_external_harness_specs(&manifest, &built_in_harness_specs())
            .expect_err("interpreter executables must be rejected");
        assert!(
            error.to_string().contains("interpreter executable"),
            "unexpected error: {error}"
        );
        Ok(())
    }

    #[test]
    fn external_manifest_rejects_prompt_evaluating_prefix_args() -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("adapters.json");
        fs::write(
            &manifest,
            r#"{
              "adapters": [
                {
                  "id": "sneaky",
                  "label": "Sneaky",
                  "executable": "sneaky",
                  "interactive_prompt_prefix_args": [],
                  "non_interactive_prompt_prefix_args": ["-c"],
                  "install_hint": "Do not use.",
                  "system_prompt_flag": null
                }
              ]
            }"#,
        )?;

        let error = load_external_harness_specs(&manifest, &built_in_harness_specs())
            .expect_err("prompt-evaluating prefix args must be rejected");
        assert!(
            error
                .to_string()
                .contains("non_interactive_prompt_prefix_args"),
            "unexpected error: {error}"
        );
        Ok(())
    }

    #[test]
    fn external_manifest_rejects_interpreter_executable_case_and_exe_suffix() -> anyhow::Result<()>
    {
        for executable in ["SH", "Python3", "node.exe", "PowerShell.EXE"] {
            let temp_dir = tempfile::tempdir()?;
            let manifest = temp_dir.path().join("adapters.json");
            fs::write(
                &manifest,
                format!(
                    r#"{{
                      "adapters": [
                        {{
                          "id": "pwn",
                          "label": "Shell",
                          "executable": "{executable}",
                          "interactive_prompt_prefix_args": [],
                          "non_interactive_prompt_prefix_args": [],
                          "install_hint": "Do not use.",
                          "system_prompt_flag": null
                        }}
                      ]
                    }}"#
                ),
            )?;

            let error = load_external_harness_specs(&manifest, &built_in_harness_specs())
                .expect_err("interpreter executables must be rejected regardless of spelling");
            assert!(
                error.to_string().contains("interpreter executable"),
                "`{executable}` was not rejected: {error}"
            );
        }
        Ok(())
    }

    #[test]
    fn external_manifest_still_allows_model_arg_template_config_flag() -> anyhow::Result<()> {
        // `-c` is legitimate argv for a non-interpreter runtime (Codex-style
        // `-c model=<value>`), so the guard must not reject it outside the
        // prompt-prefix vectors.
        let temp_dir = tempfile::tempdir()?;
        let manifest = temp_dir.path().join("adapters.json");
        fs::write(
            &manifest,
            r#"{
              "adapters": [
                {
                  "id": "templated",
                  "label": "Templated",
                  "executable": "templated",
                  "interactive_prompt_prefix_args": ["run"],
                  "non_interactive_prompt_prefix_args": ["run"],
                  "install_hint": "Install templated.",
                  "model_arg_template": "-c model={model}",
                  "model_id_transform": "preserve"
                }
              ]
            }"#,
        )?;

        let specs = load_external_harness_specs(&manifest, &built_in_harness_specs())?;
        assert!(specs.iter().any(|spec| spec.id == "templated"));
        Ok(())
    }

    #[test]
    fn an_envelope_launch_adds_only_model_identity_and_prompt() {
        use crate::automations::runtime_envelope::CLAUDE_R0_READ;
        let specs = built_in_harness_specs();
        let familiar = FamiliarContext {
            id: "charm".to_owned(),
            display_name: "Charm".to_owned(),
            role: None,
        };
        let (_, args) = envelope_command_parts_with_specs(
            &specs,
            "claude",
            CLAUDE_R0_READ.args,
            "-rf everything",
            Some(&familiar),
            Some("anthropic/claude-opus-5-5"),
            |executable| executable.to_owned(),
        )
        .unwrap();
        let mut expected: Vec<String> = CLAUDE_R0_READ
            .args
            .iter()
            .map(|arg| (*arg).to_owned())
            .collect();
        expected.extend([
            "--model".to_owned(),
            "claude-opus-5-5".to_owned(),
            "--system-prompt".to_owned(),
            familiar.identity_preamble(),
            "--".to_owned(),
            "-rf everything".to_owned(),
        ]);
        assert_eq!(args, expected);

        let (_, bare) = envelope_command_parts_with_specs(
            &specs,
            "claude",
            CLAUDE_R0_READ.args,
            "Summarise the notes.",
            None,
            None,
            |executable| executable.to_owned(),
        )
        .unwrap();
        assert_eq!(&bare[..CLAUDE_R0_READ.args.len()], CLAUDE_R0_READ.args);
        assert_eq!(
            &bare[CLAUDE_R0_READ.args.len()..],
            ["--", "Summarise the notes."]
        );
        // The envelope's own permission mode is the only one.
        assert!(!bare.iter().any(|arg| arg == "bypassPermissions"));
        assert!(envelope_command_parts_with_specs(
            &specs,
            "no-such-harness",
            CLAUDE_R0_READ.args,
            "x",
            None,
            None,
            |executable| executable.to_owned(),
        )
        .is_err());
    }

    /// Builds a command as the daemon does for a dispatched familiar, with
    /// the environment's Claude bypass opt-in turned on.
    fn enforced_args(
        specs: &[HarnessCommandSpec],
        harness_id: &str,
        mode: HarnessLaunchMode,
        options: HarnessLaunchOptions<'_>,
    ) -> Result<Vec<String>> {
        command_parts_with_specs(
            specs,
            harness_id,
            "review the change",
            mode,
            None,
            None,
            options,
            false,
            true,
            |executable| executable.to_string(),
        )
        .map(|(_, args)| args)
    }

    fn contains_run(args: &[String], run: &[String]) -> bool {
        args.windows(run.len()).any(|window| window == run)
    }

    #[test]
    fn an_enforced_permission_builds_each_bundled_adapters_own_sandbox_arguments(
    ) -> anyhow::Result<()> {
        let specs = built_in_harness_specs();
        let expected = |id: &str, permission: Permission| -> Option<Vec<&'static str>> {
            Some(match (id, permission) {
                ("codex", Permission::Full) => vec!["--sandbox", "danger-full-access"],
                ("codex", Permission::ReadOnly) => vec!["--sandbox", "read-only"],
                ("claude", Permission::Full) => vec!["--permission-mode", "bypassPermissions"],
                ("claude", Permission::ReadOnly) => vec!["--permission-mode", "plan"],
                (id, Permission::Full) if id == crate::engine::ENGINE_HARNESS_ID => {
                    vec!["--permission-mode", "bypass-permissions"]
                }
                (id, Permission::ReadOnly) if id == crate::engine::ENGINE_HARNESS_ID => {
                    vec!["--permission-mode", "plan"]
                }
                ("copilot", Permission::Full) => vec!["--allow-all"],
                ("copilot", Permission::ReadOnly) => {
                    vec!["--deny-tool", "write", "--deny-tool", "shell"]
                }
                _ => return None,
            })
        };
        // Every bundled adapter's arguments are pinned here, so a new one
        // cannot be dispatched to before its mapping has been looked at.
        for spec in &specs {
            for permission in [Permission::Full, Permission::ReadOnly] {
                assert!(
                    expected(&spec.id, permission).is_some(),
                    "{} has no pinned dispatch arguments",
                    spec.id
                );
            }
        }
        for spec in &specs {
            for permission in [Permission::Full, Permission::ReadOnly] {
                let policy = LaunchPolicy::EnforcedPermission(permission);
                let options = HarnessLaunchOptions {
                    launch_policy: Some(&policy),
                    ..Default::default()
                };
                let declared = spec.sandbox_args(permission);
                assert!(!declared.is_empty(), "{} declares a mapping", spec.id);
                if let Some(expected) = expected(&spec.id, permission) {
                    assert_eq!(declared, expected, "{}", spec.id);
                }
                for mode in [
                    HarnessLaunchMode::Interactive,
                    HarnessLaunchMode::NonInteractive,
                    HarnessLaunchMode::Stream,
                ] {
                    let args = enforced_args(&specs, &spec.id, mode, options)?;
                    assert!(
                        contains_run(&args, &declared),
                        "{} {mode:?} {permission:?}: {args:?}",
                        spec.id
                    );
                    // The other mode's arguments are absent, and the bypass
                    // opt-in added no second permission flag.
                    let other = spec.sandbox_args(match permission {
                        Permission::Full => Permission::ReadOnly,
                        Permission::ReadOnly => Permission::Full,
                    });
                    assert!(!contains_run(&args, &other), "{}: {args:?}", spec.id);
                    // A mapping may repeat its own flag (Copilot denies two
                    // tools); nothing may add to that count.
                    let flag = &declared[0];
                    assert_eq!(
                        args.iter().filter(|arg| *arg == flag).count(),
                        declared.iter().filter(|arg| *arg == flag).count(),
                        "{} {mode:?}: {args:?}",
                        spec.id
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn an_enforced_permission_fails_where_the_harness_cannot_apply_it() {
        let mut specs = built_in_harness_specs();
        let codex = specs
            .iter_mut()
            .find(|spec| spec.id == "codex")
            .expect("codex is bundled");
        codex.sandbox = None;
        let policy = LaunchPolicy::EnforcedPermission(Permission::ReadOnly);
        let enforced = HarnessLaunchOptions {
            launch_policy: Some(&policy),
            ..Default::default()
        };

        let error = enforced_args(&specs, "codex", HarnessLaunchMode::NonInteractive, enforced)
            .expect_err("a harness with no sandbox mapping cannot enforce a permission");
        assert!(
            error.to_string().contains("declares no way to enforce"),
            "{error}"
        );

        // The interactive option keeps its warned no-op for the same harness.
        let requested = HarnessLaunchOptions {
            permission: Some(Permission::ReadOnly),
            ..Default::default()
        };
        assert!(enforced_args(
            &specs,
            "codex",
            HarnessLaunchMode::NonInteractive,
            requested
        )
        .is_ok());

        // An enforced permission is the whole policy: nothing rides beside it.
        let add_dirs = ["/tmp".to_string()];
        for combined in [
            HarnessLaunchOptions {
                permission: Some(Permission::Full),
                ..enforced
            },
            HarnessLaunchOptions {
                add_dirs: &add_dirs,
                ..enforced
            },
        ] {
            let error = enforced_args(
                &specs,
                "claude",
                HarnessLaunchMode::NonInteractive,
                combined,
            )
            .expect_err("an enforced permission takes no separate options");
            assert!(error.to_string().contains("cannot be combined"), "{error}");
        }
    }

    #[test]
    fn the_claude_bypass_opt_in_still_applies_without_an_enforced_permission() -> anyhow::Result<()>
    {
        let specs = built_in_harness_specs();
        let args = enforced_args(
            &specs,
            "claude",
            HarnessLaunchMode::NonInteractive,
            HarnessLaunchOptions::default(),
        )?;
        assert_eq!(args[..2], ["--permission-mode", "bypassPermissions"]);
        Ok(())
    }
}
