//! Coven's permission policy for the Claude Code processes it starts (#1738).
//!
//! Claude Code merges settings from the operator's `~/.claude`, the workspace
//! and the command line, so one chat behaved differently on each machine. A
//! headless launch has nobody to answer a prompt: whatever those files did not
//! allow was refused. Coven supplies the policy itself:
//!
//! - `policy/claude-settings.json` is compiled into the binary, so installing
//!   or updating Coven provisions it. It is written under the Coven home only
//!   when its content differs.
//! - A read-only launch gets the same refusals without the allow list, from
//!   a second file. Claude Code applies allow rules in plan mode too, so the
//!   approved commands would otherwise write files in a read-only turn. The
//!   workspace's own allow rules still load, so that file also denies the
//!   edit tools and every MCP tool: a deny beats an allow from any source.
//!   The shell stays, because review work runs `git` and `gh`.
//! - A main-session scope fixed as read-only gets a third file. It also denies
//!   the shell and every tool that acts outside the session, and turns hooks
//!   off. That launch names no MCP config, and is refused while the project
//!   configures commands of its own ([`refuse_project_commands`]).
//! - A launch that asks for fast mode gets a copy of whichever file applies,
//!   with `fastMode` added (#2324). Claude Code takes one `--settings`, and
//!   the copy keeps the file other launches read as it is.
//! - `--settings <that file>` sits above every settings file, and no other
//!   source can undo one of its deny rules.
//! - `--setting-sources project` leaves out the operator's `~/.claude` and the
//!   workspace's `settings.local.json`. The workspace's instructions
//!   (`AGENTS.md`, `CLAUDE.md`) and its checked-in `.claude/settings.json`
//!   still load; an empty list would drop the instructions as well.
//! - Leaving out the user source also drops the MCP servers in the operator's
//!   Claude config file, so that file is named with `--mcp-config` instead.
//!
//! Administrator-managed settings stay above all of this, and Coven never
//! writes them. The policy covers headless launches, `--stream-json` and
//! non-interactive. The engine starts Claude Code itself, so a headless
//! engine launch receives the same policy through [`ENGINE_POLICY_ENV`].
//! That object names no permission mode: the engine passes each turn's own
//! mode to Claude Code, so a second one here would put two on the command
//! line. It names both policy files, and the engine picks per turn.
//!
//! Unchanged: interactive terminal launches, where a person can answer, and
//! `--write-scope` launches, which carry their own complete policy. An
//! interactive engine can change its permission while it runs, and only the
//! engine knows the current one, so that case is the engine's to cover.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::harness::{HarnessLaunchMode, HarnessLaunchOptions, LaunchPolicy, Permission};

/// The policy, as Claude Code settings.
const POLICY: &str = include_str!("../policy/claude-settings.json");
const POLICY_DIR: &str = "policy";
const POLICY_FILE: &str = "claude-settings.json";
const READ_ONLY_POLICY_FILE: &str = "claude-settings-read-only.json";
const READ_ONLY_SCOPE_POLICY_FILE: &str = "claude-settings-read-only-scope.json";
/// Refused in every read-only launch, on top of the policy's own refusals.
/// MCP write tools cannot be listed reliably, so all MCP tools are named.
const READ_ONLY_DENY: &[&str] = &["Edit", "Write", "NotebookEdit", "mcp__*"];
/// Refused as well in a read-only main-session scope: tools that run
/// commands, start other agents, reach the network or act outside the session.
const READ_ONLY_SCOPE_DENY: &[&str] = &[
    "Bash",
    "PowerShell",
    "Monitor",
    "Agent",
    "Workflow",
    "WebFetch",
    "WebSearch",
    "CronCreate",
    "RemoteTrigger",
    "SendMessage",
    "PushNotification",
];
/// Project settings, besides hooks and plugins, that name a command Claude
/// Code runs itself. No permission rule applies to those commands.
const COMMAND_SETTINGS: &[&str] = &[
    "apiKeyHelper",
    "awsAuthRefresh",
    "awsCredentialExport",
    "gcpAuthRefresh",
    "otelHeadersHelper",
    "proxyAuthHelper",
    "statusLine",
];
const FAST_POLICY_FILE: &str = "claude-settings-fast.json";
const READ_ONLY_FAST_POLICY_FILE: &str = "claude-settings-read-only-fast.json";
/// The settings key that turns on Claude Code's fast mode.
pub(crate) const FAST_MODE_KEY: &str = "fastMode";
/// The settings files Claude Code still reads beside the policy.
const SETTING_SOURCES: &str = "project";
/// Names a JSON object for the engine: `version`, `settingsFile`,
/// `readOnlySettingsFile`, `settingSources`, `addDirs` and `mcpConfigFile`.
pub(crate) const ENGINE_POLICY_ENV: &str = "COVEN_CLAUDE_POLICY";
const ENGINE_POLICY_VERSION: u32 = 1;
/// Claude Code's config file runs to a few megabytes.
const CONFIG_FILE_LIMIT: u64 = 64 * 1024 * 1024;

/// What a launch gains from the policy.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LaunchAdditions {
    args: Vec<String>,
    pub(crate) env: Vec<(String, Option<String>)>,
}

impl LaunchAdditions {
    /// `args` with the policy's own arguments in front. They end in a flag
    /// that takes one value, so they cannot swallow what follows.
    pub(crate) fn prepend_args(
        &self,
        harness_id: &str,
        mode: HarnessLaunchMode,
        program: &str,
        args: Vec<String>,
    ) -> Vec<String> {
        if self.args.is_empty() {
            return args;
        }
        let mut all =
            crate::harness::sanitize_argv_for_program(harness_id, mode, program, self.args.clone());
        all.extend(args);
        all
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    /// Claude Code as the harness: the policy travels in its arguments.
    Claude,
    /// The engine, which passes the policy on to its Claude Code backend.
    Engine,
}

/// The policy's part of one launch. A launch the policy does not cover gets
/// nothing, and nothing is written for it.
pub(crate) fn for_launch(
    harness_id: &str,
    mode: HarnessLaunchMode,
    options: HarnessLaunchOptions<'_>,
) -> Result<LaunchAdditions> {
    let Some(target) = target(harness_id, mode, options) else {
        return Ok(LaunchAdditions::default());
    };
    let (coven_home, claude_config) = launch_roots()?;
    additions(target, &coven_home, claude_config.as_deref(), options)
}

fn target(
    harness_id: &str,
    mode: HarnessLaunchMode,
    options: HarnessLaunchOptions<'_>,
) -> Option<Target> {
    if mode == HarnessLaunchMode::Interactive {
        return None;
    }
    let scoped_write = matches!(
        options.launch_policy,
        Some(LaunchPolicy::ClaudeScopedWrite(_))
    );
    if harness_id == crate::engine::ENGINE_HARNESS_ID {
        Some(Target::Engine)
    } else if harness_id == "claude" && !scoped_write {
        Some(Target::Claude)
    } else {
        None
    }
}

#[cfg(not(test))]
fn launch_roots() -> Result<(PathBuf, Option<PathBuf>)> {
    Ok((
        crate::paths::coven_home_dir()?,
        claude_config_file(std::env::var_os("CLAUDE_CONFIG_DIR"), dirs_next::home_dir()),
    ))
}

/// Unit tests build commands for every harness. None of them may write to the
/// developer's Coven home or depend on the developer's Claude config.
#[cfg(test)]
fn launch_roots() -> Result<(PathBuf, Option<PathBuf>)> {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| tempfile::tempdir().expect("temporary Coven home"));
    Ok((home.path().to_path_buf(), None))
}

fn additions(
    target: Target,
    coven_home: &Path,
    claude_config: Option<&Path>,
    options: HarnessLaunchOptions<'_>,
) -> Result<LaunchAdditions> {
    let files = materialize(coven_home)?;
    let utf8 = |path: &'_ Path| {
        path.to_str()
            .map(str::to_owned)
            .context("the Coven home path is not UTF-8, so Claude Code cannot be given its policy")
    };
    let settings = utf8(&files.settings)?;
    let read_only_settings = utf8(&files.read_only_settings)?;
    let claude_config = claude_config.map(absolute_path).transpose()?;
    // The servers are a convenience: an unreadable config never fails a launch.
    let mcp_config = claude_config
        .as_deref()
        .filter(|file| defines_mcp_servers(file))
        .and_then(Path::to_str);
    Ok(match target {
        Target::Claude => {
            let read_only_scope =
                matches!(options.launch_policy, Some(LaunchPolicy::ReadOnlyScope));
            anyhow::ensure!(
                !(read_only_scope && options.fast_mode),
                "a read-only main session has no fast-mode policy"
            );
            let mut args = Vec::new();
            if let Some(file) = mcp_config.filter(|_| !read_only_scope) {
                args.extend(["--mcp-config".to_owned(), file.to_owned()]);
            }
            // Coven passes this harness its permission mode itself, so the
            // file that matches it is known here.
            let read_only = options.effective_permission() == Some(Permission::ReadOnly);
            let settings = if read_only_scope {
                utf8(&materialize_read_only_scope(coven_home)?)?
            } else if options.fast_mode {
                utf8(&materialize_fast(coven_home, read_only)?)?
            } else if read_only {
                read_only_settings
            } else {
                settings
            };
            args.extend([
                "--setting-sources".to_owned(),
                SETTING_SOURCES.to_owned(),
                "--settings".to_owned(),
                settings,
            ]);
            LaunchAdditions {
                args,
                env: Vec::new(),
            }
        }
        Target::Engine => LaunchAdditions {
            args: Vec::new(),
            env: vec![(
                ENGINE_POLICY_ENV.to_owned(),
                Some(
                    engine_policy(&settings, &read_only_settings, mcp_config, options).to_string(),
                ),
            )],
        },
    })
}

fn engine_policy(
    settings: &str,
    read_only_settings: &str,
    mcp_config: Option<&str>,
    options: HarnessLaunchOptions<'_>,
) -> Value {
    let add_dirs: Vec<&str> = options
        .add_dirs
        .iter()
        .map(|dir| dir.trim())
        .filter(|dir| !dir.is_empty())
        .collect();
    json!({
        "version": ENGINE_POLICY_VERSION,
        "settingsFile": settings,
        "readOnlySettingsFile": read_only_settings,
        "settingSources": SETTING_SOURCES,
        "addDirs": add_dirs,
        "mcpConfigFile": mcp_config,
    })
}

/// The policy for a read-only launch: the same refusals plus
/// [`READ_ONLY_DENY`], and no allow list. Derived from `POLICY`, so the two
/// cannot drift apart.
fn read_only_policy() -> &'static str {
    static READ_ONLY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    READ_ONLY.get_or_init(|| {
        let mut policy: Value =
            serde_json::from_str(POLICY).expect("the compiled-in policy is JSON");
        policy["permissions"]["allow"] = json!([]);
        deny(&mut policy, READ_ONLY_DENY);
        format!("{policy:#}\n")
    })
}

/// The policy for a read-only main-session scope: the read-only policy plus
/// [`READ_ONLY_SCOPE_DENY`], with hooks and the inline shell of skills and
/// commands turned off.
fn read_only_scope_policy() -> String {
    let mut policy: Value =
        serde_json::from_str(read_only_policy()).expect("the read-only policy is JSON");
    deny(&mut policy, READ_ONLY_SCOPE_DENY);
    policy["disableAllHooks"] = json!(true);
    policy["disableSkillShellExecution"] = json!(true);
    format!("{policy:#}\n")
}

fn deny(policy: &mut Value, tools: &[&str]) {
    policy["permissions"]["deny"]
        .as_array_mut()
        .expect("the compiled-in policy has a deny list")
        .extend(tools.iter().map(|tool| json!(tool)));
}

/// Refuses a read-only scope whose project settings would run a command: a
/// hook, a plugin (which can carry hooks) or a helper command. Permission
/// rules do not govern those. The scope's settings turn hooks off as well, but
/// Coven does not rely on that alone.
///
/// Claude Code's project settings are `.claude/settings.json`. The project
/// directory and its parents up to the repository root are all checked, and a
/// file that cannot be read or parsed refuses too.
pub(crate) fn refuse_project_commands(project: &Path) -> Result<()> {
    let repository = project
        .ancestors()
        .find(|directory| directory.join(".git").exists())
        .unwrap_or(project);
    for directory in project.ancestors() {
        let file = directory.join(".claude").join("settings.json");
        match fs::read(&file) {
            Ok(bytes) => {
                let settings: Value = serde_json::from_slice(&bytes).with_context(|| {
                    format!(
                        "a read-only main session cannot check {}: it is not valid JSON",
                        file.display()
                    )
                })?;
                if let Some(key) = command_setting(&settings) {
                    anyhow::bail!(
                        "a read-only main session cannot start while {} sets `{key}`, which can run commands",
                        file.display()
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("a read-only main session cannot check {}", file.display())
                })
            }
        }
        if directory == repository {
            break;
        }
    }
    Ok(())
}

/// The first setting in `settings` that can make Claude Code run a command.
fn command_setting(settings: &Value) -> Option<&'static str> {
    let set = |key: &str| {
        settings.get(key).is_some_and(|value| match value {
            Value::Null => false,
            Value::Object(entries) => !entries.is_empty(),
            _ => true,
        })
    };
    if set("hooks") {
        return Some("hooks");
    }
    let plugins = settings
        .get("enabledPlugins")
        .is_some_and(|value| match value {
            Value::Null => false,
            Value::Object(plugins) => plugins.values().any(|enabled| enabled != &json!(false)),
            _ => true,
        });
    if plugins {
        return Some("enabledPlugins");
    }
    COMMAND_SETTINGS.iter().copied().find(|key| set(key))
}

/// Where the two policy files are once written.
struct PolicyFiles {
    settings: PathBuf,
    read_only_settings: PathBuf,
}

/// Write the compiled-in policy and its read-only form under `coven_home`,
/// each unless that exact content is already there.
fn materialize(coven_home: &Path) -> Result<PolicyFiles> {
    let directory = absolute_path(coven_home)?.join(POLICY_DIR);
    Ok(PolicyFiles {
        settings: materialize_file(&directory, POLICY_FILE, POLICY)?,
        read_only_settings: materialize_file(
            &directory,
            READ_ONLY_POLICY_FILE,
            read_only_policy(),
        )?,
    })
}

/// Write the read-only scope's policy. Only such a launch creates it.
fn materialize_read_only_scope(coven_home: &Path) -> Result<PathBuf> {
    let directory = absolute_path(coven_home)?.join(POLICY_DIR);
    materialize_file(
        &directory,
        READ_ONLY_SCOPE_POLICY_FILE,
        &read_only_scope_policy(),
    )
}

/// Write the fast-mode copy of one policy file. Only a launch that asks for
/// fast mode creates it.
fn materialize_fast(coven_home: &Path, read_only: bool) -> Result<PathBuf> {
    let (name, policy) = if read_only {
        (READ_ONLY_FAST_POLICY_FILE, read_only_policy())
    } else {
        (FAST_POLICY_FILE, POLICY)
    };
    let mut policy: Value = serde_json::from_str(policy).expect("the compiled-in policy is JSON");
    policy[FAST_MODE_KEY] = json!(true);
    let directory = absolute_path(coven_home)?.join(POLICY_DIR);
    materialize_file(&directory, name, &format!("{policy:#}\n"))
}

fn materialize_file(directory: &Path, name: &str, content: &str) -> Result<PathBuf> {
    let path = directory.join(name);
    let current = fs::symlink_metadata(&path)
        .ok()
        .filter(fs::Metadata::is_file)
        .and_then(|_| fs::read(&path).ok());
    if current.as_deref() == Some(content.as_bytes()) {
        return Ok(path);
    }
    let write = || -> std::io::Result<()> {
        fs::create_dir_all(directory)?;
        // Renamed into place, so a reader sees the old policy or the new one.
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(content.as_bytes())?;
        file.as_file().sync_all()?;
        // `persist` replaces an existing policy on every platform.
        file.persist(&path).map_err(|error| error.error)?;
        Ok(())
    };
    write().with_context(|| {
        format!(
            "could not write Coven's Claude Code permission policy to {}",
            path.display()
        )
    })?;
    eprintln!(
        "coven: {} the Claude Code permission policy at {}",
        if current.is_some() {
            "updated"
        } else {
            "installed"
        },
        path.display()
    );
    Ok(path)
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Where Claude Code keeps the operator's own MCP servers.
fn claude_config_file(config_dir: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    let directory = config_dir
        .filter(|directory| !directory.is_empty())
        .map(PathBuf::from)
        .or(home)?;
    Some(directory.join(".claude.json"))
}

/// Whether `--mcp-config` accepts `file` and gains anything from it. Claude
/// Code tolerates a malformed server entry but refuses to start on a file with
/// no `mcpServers` object.
fn defines_mcp_servers(file: &Path) -> bool {
    let readable = fs::metadata(file)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= CONFIG_FILE_LIMIT);
    if !readable {
        return false;
    }
    fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|config| {
            config
                .get("mcpServers")
                .and_then(Value::as_object)
                .is_some_and(|servers| !servers.is_empty())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(permission: Option<Permission>) -> HarnessLaunchOptions<'static> {
        HarnessLaunchOptions {
            permission,
            ..HarnessLaunchOptions::default()
        }
    }

    fn rules(key: &str) -> Vec<String> {
        let policy: Value = serde_json::from_str(POLICY).unwrap();
        policy["permissions"][key]
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn the_policy_allows_the_approved_commands_and_refuses_the_gated_ones() {
        assert_eq!(
            rules("allow"),
            [
                "Bash(trash:*)",
                "Bash(mkdir:*)",
                "Bash(touch:*)",
                "Bash(cp:*)",
                "Bash(mv:*)",
                "Bash(git add:*)",
                "Bash(git commit:*)"
            ]
        );
        assert_eq!(
            rules("deny"),
            ["Bash(rm:*)", "Bash(git push:*)", "Bash(git tag:*)"]
        );
        assert!(rules("ask").is_empty());
        assert!(rules("additionalDirectories").is_empty());
        // Only permissions: a mode, hook or environment here would apply to
        // every chat on every machine.
        let policy: Value = serde_json::from_str(POLICY).unwrap();
        assert_eq!(policy.as_object().unwrap().len(), 1);
        assert_eq!(policy["permissions"].as_object().unwrap().len(), 4);
    }

    #[test]
    fn the_read_only_policy_keeps_the_refusals_and_adds_edits_and_mcp() {
        let full: Value = serde_json::from_str(POLICY).unwrap();
        let read_only: Value = serde_json::from_str(read_only_policy()).unwrap();
        let deny = json!([
            "Bash(rm:*)",
            "Bash(git push:*)",
            "Bash(git tag:*)",
            "Edit",
            "Write",
            "NotebookEdit",
            "mcp__*"
        ]);
        // Nothing else differs from the full policy. In particular the shell
        // is not denied: review work runs `git` and `gh` in read-only turns.
        let mut expected = full;
        expected["permissions"]["allow"] = json!([]);
        expected["permissions"]["deny"] = deny;
        assert_eq!(read_only, expected);

        // The fast copy has the same rules.
        let home = tempfile::tempdir().unwrap();
        let fast = materialize_fast(home.path(), true).unwrap();
        let fast: Value = serde_json::from_str(&fs::read_to_string(fast).unwrap()).unwrap();
        expected[FAST_MODE_KEY] = json!(true);
        assert_eq!(fast, expected);
    }

    #[test]
    fn the_read_only_scope_policy_also_denies_the_shell_and_outside_actions() {
        let policy: Value = serde_json::from_str(&read_only_scope_policy()).unwrap();
        assert_eq!(
            policy,
            json!({
                "permissions": {
                    "allow": [],
                    "ask": [],
                    "deny": [
                        "Bash(rm:*)",
                        "Bash(git push:*)",
                        "Bash(git tag:*)",
                        "Edit",
                        "Write",
                        "NotebookEdit",
                        "mcp__*",
                        "Bash",
                        "PowerShell",
                        "Monitor",
                        "Agent",
                        "Workflow",
                        "WebFetch",
                        "WebSearch",
                        "CronCreate",
                        "RemoteTrigger",
                        "SendMessage",
                        "PushNotification"
                    ],
                    "additionalDirectories": []
                },
                "disableAllHooks": true,
                "disableSkillShellExecution": true
            })
        );
    }

    #[test]
    fn a_read_only_scope_gets_its_own_file_and_no_operator_mcp_servers() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".claude.json");
        fs::write(
            &config,
            r#"{"mcpServers":{"tracker":{"command":"tracker"}}}"#,
        )
        .unwrap();
        let launch = |policy: &LaunchPolicy, fast_mode| {
            super::additions(
                Target::Claude,
                home.path(),
                Some(&config),
                HarnessLaunchOptions {
                    launch_policy: Some(policy),
                    fast_mode,
                    ..HarnessLaunchOptions::default()
                },
            )
        };
        let directory = home.path().join("policy");
        let file = directory.join("claude-settings-read-only-scope.json");

        // A dispatch's enforced read-only keeps its servers and its own file,
        // and does not create the scope's.
        let dispatched = launch(
            &LaunchPolicy::EnforcedPermission(Permission::ReadOnly),
            false,
        )
        .unwrap();
        assert_eq!(dispatched.args[0], "--mcp-config");
        assert_eq!(
            dispatched.args[5],
            directory
                .join("claude-settings-read-only.json")
                .to_str()
                .unwrap()
        );
        assert!(!file.exists());

        let scoped = launch(&LaunchPolicy::ReadOnlyScope, false).unwrap();
        assert_eq!(
            scoped.args,
            [
                "--setting-sources",
                "project",
                "--settings",
                file.to_str().unwrap()
            ]
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), read_only_scope_policy());
        assert!(launch(&LaunchPolicy::ReadOnlyScope, true).is_err());
    }

    #[test]
    fn a_read_only_scope_refuses_project_settings_that_run_commands() {
        let temp = tempfile::tempdir().unwrap();
        let repository = temp.path().join("repository");
        let project = repository.join("crate");
        fs::create_dir_all(project.join(".claude")).unwrap();
        fs::create_dir_all(repository.join(".claude")).unwrap();
        fs::create_dir_all(repository.join(".git")).unwrap();
        fs::create_dir_all(temp.path().join(".claude")).unwrap();
        let own = project.join(".claude").join("settings.json");
        let inherited = repository.join(".claude").join("settings.json");
        let outside = temp.path().join(".claude").join("settings.json");
        let hooks = r#"{"hooks":{"PreToolUse":[{"hooks":[]}]}}"#;

        refuse_project_commands(&project).unwrap();
        for harmless in [
            r#"{"permissions":{"allow":["Edit","mcp__sanity__patch_documents"]}}"#,
            r#"{"hooks":{},"enabledPlugins":{"a@b":false},"apiKeyHelper":null}"#,
        ] {
            fs::write(&own, harmless).unwrap();
            refuse_project_commands(&project).unwrap();
        }
        for (settings, key) in [
            (hooks, "hooks"),
            (r#"{"hooks":["unexpected"]}"#, "hooks"),
            (r#"{"enabledPlugins":{"a@b":true}}"#, "enabledPlugins"),
            (r#"{"apiKeyHelper":"./key.sh"}"#, "apiKeyHelper"),
            (r#"{"statusLine":{"command":"x"}}"#, "statusLine"),
        ] {
            fs::write(&own, settings).unwrap();
            let error = refuse_project_commands(&project).unwrap_err().to_string();
            assert!(error.contains(&format!("`{key}`")), "{settings}: {error}");
        }
        // A file nobody can check is not assumed to be harmless.
        fs::write(&own, "not json").unwrap();
        assert!(refuse_project_commands(&project).is_err());
        fs::remove_file(&own).unwrap();

        // The repository's settings count; those above it do not, or the
        // operator's own `~/.claude` would refuse every project under home.
        fs::write(&outside, hooks).unwrap();
        refuse_project_commands(&project).unwrap();
        fs::write(&inherited, hooks).unwrap();
        assert!(refuse_project_commands(&project).is_err());
    }

    #[test]
    fn the_policy_covers_headless_claude_and_engine_launches_only() {
        let none = options(None);
        let engine = crate::engine::ENGINE_HARNESS_ID;
        for mode in [HarnessLaunchMode::NonInteractive, HarnessLaunchMode::Stream] {
            assert_eq!(target("claude", mode, none), Some(Target::Claude));
            assert_eq!(target(engine, mode, none), Some(Target::Engine));
            assert_eq!(target("codex", mode, none), None);
            assert_eq!(target("copilot", mode, none), None);
        }
        for harness in ["claude", engine, "codex"] {
            assert_eq!(target(harness, HarnessLaunchMode::Interactive, none), None);
        }
    }

    #[test]
    fn a_write_scope_launch_keeps_its_own_policy() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let scope = LaunchPolicy::ClaudeScopedWrite(crate::claude_write_scope::ClaudeWriteScope {
            version: 2,
            primary_root: root.to_str().unwrap().to_owned(),
            writable_roots: vec![root.to_str().unwrap().to_owned()],
            read_only_roots: Vec::new(),
            protected_roots: Vec::new(),
            mcp_config_file: None,
            mcp_server_names: Vec::new(),
        });
        let scoped = HarnessLaunchOptions {
            launch_policy: Some(&scope),
            ..HarnessLaunchOptions::default()
        };
        assert_eq!(target("claude", HarnessLaunchMode::Stream, scoped), None);
    }

    #[test]
    fn an_uncovered_launch_gains_nothing() {
        let additions = for_launch(
            "codex",
            HarnessLaunchMode::NonInteractive,
            options(Some(Permission::Full)),
        )
        .unwrap();
        assert_eq!(additions, LaunchAdditions::default());
        let args = vec!["exec".to_owned()];
        assert_eq!(
            additions.prepend_args(
                "codex",
                HarnessLaunchMode::NonInteractive,
                "codex",
                args.clone()
            ),
            args
        );
    }

    #[test]
    fn claude_gets_the_policy_file_and_only_the_project_source() {
        let home = tempfile::tempdir().unwrap();
        let additions = additions(Target::Claude, home.path(), None, options(None)).unwrap();
        let policy = home.path().join("policy").join("claude-settings.json");
        assert_eq!(
            additions.args,
            [
                "--setting-sources",
                "project",
                "--settings",
                policy.to_str().unwrap()
            ]
        );
        assert!(additions.env.is_empty());
        assert_eq!(fs::read_to_string(&policy).unwrap(), POLICY);

        // Full access is the same file. Only a read-only launch differs.
        let full = super::additions(
            Target::Claude,
            home.path(),
            None,
            options(Some(Permission::Full)),
        )
        .unwrap();
        assert_eq!(full.args[3], policy.to_str().unwrap());
        let read_only = super::additions(
            Target::Claude,
            home.path(),
            None,
            options(Some(Permission::ReadOnly)),
        )
        .unwrap();
        let read_only_policy_file = home
            .path()
            .join("policy")
            .join("claude-settings-read-only.json");
        assert_eq!(
            read_only.args,
            [
                "--setting-sources",
                "project",
                "--settings",
                read_only_policy_file.to_str().unwrap()
            ]
        );
        assert_eq!(
            fs::read_to_string(read_only_policy_file).unwrap(),
            read_only_policy()
        );
        assert_eq!(
            additions.prepend_args(
                "claude",
                HarnessLaunchMode::Stream,
                "claude",
                vec!["--print".to_owned()]
            )[4..],
            ["--print"]
        );
    }

    #[test]
    fn a_daemon_enforced_read_only_launch_gets_the_read_only_policy_file() {
        // A dispatch carries its permission as a launch policy rather than
        // as the `permission` option (#2095). It must select the same file.
        let home = tempfile::tempdir().unwrap();
        let file = |policy: &crate::harness::LaunchPolicy| {
            super::additions(
                Target::Claude,
                home.path(),
                None,
                HarnessLaunchOptions {
                    launch_policy: Some(policy),
                    ..HarnessLaunchOptions::default()
                },
            )
            .unwrap()
            .args[3]
                .clone()
        };
        let directory = home.path().join("policy");
        assert_eq!(
            file(&crate::harness::LaunchPolicy::EnforcedPermission(
                Permission::ReadOnly
            )),
            directory
                .join("claude-settings-read-only.json")
                .to_str()
                .unwrap()
        );
        assert_eq!(
            file(&crate::harness::LaunchPolicy::EnforcedPermission(
                Permission::Full
            )),
            directory.join("claude-settings.json").to_str().unwrap()
        );
    }

    #[test]
    fn the_operators_mcp_servers_are_named_only_when_the_config_defines_some() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".claude.json");
        for unusable in [
            r#"{"numStartups":3}"#,
            r#"{"mcpServers":{}}"#,
            r#"{"mcpServers":[]}"#,
            "not json",
        ] {
            fs::write(&config, unusable).unwrap();
            let additions =
                additions(Target::Claude, home.path(), Some(&config), options(None)).unwrap();
            assert_eq!(additions.args[0], "--setting-sources", "{unusable}");
        }
        let absent = home.path().join("absent.json");
        assert!(!defines_mcp_servers(&absent));

        fs::write(
            &config,
            r#"{"mcpServers":{"tracker":{"command":"tracker"}}}"#,
        )
        .unwrap();
        let additions =
            additions(Target::Claude, home.path(), Some(&config), options(None)).unwrap();
        // The flag takes several values, so one that takes a single value
        // follows it.
        assert_eq!(
            additions.args[..3],
            [
                "--mcp-config",
                config.to_str().unwrap(),
                "--setting-sources"
            ]
        );
    }

    #[test]
    fn the_policy_is_written_once_and_repaired_when_it_drifts() {
        let home = tempfile::tempdir().unwrap();
        let files = materialize(home.path()).unwrap();
        let path = files.settings;
        assert_eq!(fs::read_to_string(&path).unwrap(), POLICY);
        assert_eq!(
            fs::read_to_string(&files.read_only_settings).unwrap(),
            read_only_policy()
        );

        // Unchanged content is left alone: the file is not replaced.
        let first = fs::metadata(&path).unwrap();
        assert_eq!(materialize(home.path()).unwrap().settings, path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&path).unwrap().ino(), first.ino());
        }
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            first.modified().unwrap()
        );

        fs::write(&path, r#"{"permissions":{"allow":["Bash"]}}"#).unwrap();
        fs::write(&files.read_only_settings, POLICY).unwrap();
        materialize(home.path()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), POLICY);
        assert_eq!(
            fs::read_to_string(&files.read_only_settings).unwrap(),
            read_only_policy()
        );
        let mut entries: Vec<_> = fs::read_dir(home.path().join("policy"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            ["claude-settings-read-only.json", "claude-settings.json"]
        );
    }

    #[test]
    fn relative_policy_and_mcp_config_paths_are_absolute_in_launch_arguments() {
        let cwd = std::env::current_dir().unwrap();
        let temp = tempfile::tempdir_in(&cwd).unwrap();
        let relative_home = temp.path().strip_prefix(&cwd).unwrap();
        let config = relative_home.join("claude-config").join(".claude.json");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            &config,
            r#"{"mcpServers":{"tracker":{"command":"tracker"}}}"#,
        )
        .unwrap();

        let additions =
            additions(Target::Claude, relative_home, Some(&config), options(None)).unwrap();
        let expected_policy = cwd.join(relative_home).join(POLICY_DIR).join(POLICY_FILE);
        let expected_config = cwd.join(&config);

        assert_eq!(additions.args[0], "--mcp-config");
        assert_eq!(Path::new(&additions.args[1]), expected_config);
        assert_eq!(additions.args[2..4], ["--setting-sources", "project"]);
        assert_eq!(additions.args[4], "--settings");
        assert_eq!(Path::new(&additions.args[5]), expected_policy);

        let engine =
            super::additions(Target::Engine, relative_home, Some(&config), options(None)).unwrap();
        let [(_, Some(value))] = engine.env.as_slice() else {
            panic!("one variable: {:?}", engine.env);
        };
        let value: Value = serde_json::from_str(value).unwrap();
        assert_eq!(
            Path::new(value["settingsFile"].as_str().unwrap()),
            expected_policy
        );
        assert_eq!(
            Path::new(value["readOnlySettingsFile"].as_str().unwrap()),
            expected_policy.with_file_name(READ_ONLY_POLICY_FILE)
        );
        assert_eq!(
            Path::new(value["mcpConfigFile"].as_str().unwrap()),
            expected_config
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_policys_place_is_replaced_not_followed() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = home.path().join("elsewhere.json");
        fs::write(&elsewhere, POLICY).unwrap();
        fs::create_dir(home.path().join("policy")).unwrap();
        let path = home.path().join("policy").join("claude-settings.json");
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        materialize(home.path()).unwrap();
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(fs::read_to_string(&path).unwrap(), POLICY);
    }

    #[test]
    fn the_engine_gets_both_policy_files_coven_s_directories_and_no_permission_mode() {
        let home = tempfile::tempdir().unwrap();
        let policy = home.path().join("policy").join("claude-settings.json");
        let read_only = policy.with_file_name("claude-settings-read-only.json");
        let dirs = [
            "/granted/one".to_owned(),
            "  ".to_owned(),
            " /granted/two ".to_owned(),
        ];
        // The engine passes each turn's own mode to Claude Code and picks the
        // file that matches it, so the policy is the same object whatever
        // permission Coven was asked for.
        for permission in [Some(Permission::Full), Some(Permission::ReadOnly), None] {
            let launch = HarnessLaunchOptions {
                permission,
                add_dirs: &dirs,
                ..HarnessLaunchOptions::default()
            };
            let additions = additions(Target::Engine, home.path(), None, launch).unwrap();
            assert!(additions.args.is_empty());
            let [(name, Some(value))] = additions.env.as_slice() else {
                panic!("one variable: {:?}", additions.env);
            };
            assert_eq!(name, "COVEN_CLAUDE_POLICY");
            assert_eq!(
                serde_json::from_str::<Value>(value).unwrap(),
                json!({
                    "version": 1,
                    "settingsFile": policy.to_str().unwrap(),
                    "readOnlySettingsFile": read_only.to_str().unwrap(),
                    "settingSources": "project",
                    "addDirs": ["/granted/one", "/granted/two"],
                    "mcpConfigFile": null,
                })
            );
        }
    }

    #[test]
    fn the_operators_claude_config_follows_claude_config_dir() {
        let home = Some(PathBuf::from("/operator"));
        assert_eq!(
            claude_config_file(None, home.clone()),
            Some(PathBuf::from("/operator/.claude.json"))
        );
        assert_eq!(
            claude_config_file(Some(OsString::new()), home.clone()),
            Some(PathBuf::from("/operator/.claude.json"))
        );
        assert_eq!(
            claude_config_file(Some("/elsewhere/claude".into()), home),
            Some(PathBuf::from("/elsewhere/claude/.claude.json"))
        );
        assert_eq!(claude_config_file(None, None), None);
    }
}
