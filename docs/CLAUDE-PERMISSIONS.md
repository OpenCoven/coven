---
title: "Claude Code permission policy"
description: "The one permission policy Coven gives every headless Claude Code process it starts, how it is provisioned, and what still sits above and below it."
---

# Claude Code permission policy

Coven starts Claude Code in two headless ways: as the `claude` harness, and as
the backend the `coven-code` engine uses to reach a Claude subscription. Both
carry one policy that ships inside the `coven` binary, so a chat behaves the
same on every machine. Issue [#1738](https://github.com/OpenCoven/coven/issues/1738)
has the measurements behind this design.

The engine applies the policy only in Coven Code releases after 0.9.2. See
[Engine version](#engine-version).

## What a headless launch gets

| Argument | Effect |
|---|---|
| `--settings <COVEN_HOME>/policy/claude-settings.json` | Coven's rules sit above project and user settings; administrator-managed settings still rank higher. A read-only launch gets `claude-settings-read-only.json` from the same folder instead. |
| `--setting-sources project` | Claude Code does not read the operator's `~/.claude/settings.json` or the workspace's `.claude/settings.local.json`. |
| `--permission-mode <mode>` | Not part of the policy, and passed once. `coven run --permission full` maps to `bypassPermissions`, and `read-only` to `plan`. With no `--permission`, Claude Code stays in its headless default, which refuses whatever no rule allows. The `claude` harness gets the argument from Coven; the engine passes each turn's own mode. |
| `--mcp-config <Claude config file>` | Only when the operator's Claude config file defines MCP servers. Leaving out the user source would otherwise drop them. |

The policy file is [`crates/coven-cli/policy/claude-settings.json`](../crates/coven-cli/policy/claude-settings.json):

- **Allowed without asking:** `trash`, `mkdir`, `touch`, `cp`, `mv`, `git add`, `git commit`.
- **Refused:** `rm`, `git push`, `git tag`.

A read-only launch keeps the refusals and drops the allow list. Claude Code
applies allow rules in plan mode as well, so with the list in place `touch` or
`cp` would write a file in a read-only turn. Coven derives the read-only file
from the policy file, so the two cannot drift apart.

The workspace's own allow rules load in a read-only launch too, and may allow
edits or an MCP tool that writes. The read-only file therefore also refuses
`Edit`, `Write`, `NotebookEdit` and `mcp__*`: a deny beats an allow from any
source. Two things stop working in such a launch: Claude Code cannot save a
plan file, and MCP tools that only read are refused with the rest, because
write tools cannot be told apart reliably.

The shell stays, so `git show`, `gh pr view` and similar review commands work.
**An ordinary read-only launch is therefore not containment:** a shell command
can still write files.

A headless session has nobody to answer a prompt, so "refused" is final for
that turn. Under full access everything else runs. The allow list matters in
the other modes.

The refusals are a guardrail, not a security boundary: a shell command can
delete a file without calling `rm`. Use `--write-scope` when writes must be
confined.

## Read-only main-session scopes

A main-session scope whose first turn set `permission: "read-only"` (see the
[API contract](API-CONTRACT.md#read-only-scopes)) is stricter than
`--permission read-only`. Its launches get `claude-settings-read-only-scope.json`,
which holds the read-only refusals and also refuses:

| Refused | Why |
|---|---|
| `Bash`, `PowerShell`, `Monitor` | They run commands. |
| `Agent`, `Workflow` | Whether a subagent inherits the refusals is not documented. |
| `WebFetch`, `WebSearch` | They could carry workspace text out if a file holds injected instructions. |
| `CronCreate`, `RemoteTrigger`, `SendMessage`, `PushNotification` | They act outside the session. |

A list of refusals misses tools that do not exist yet, so the launch also
passes `--tools Read,Glob,Grep` and `--strict-mcp-config`, and leaves out the
operator's `--mcp-config`.

Hooks and helper commands are not subject to permission rules. The file sets
`disableAllHooks` and `disableSkillShellExecution`, and Coven also refuses to
start such a scope while the project's checked-in settings define hooks, enable
a plugin, or name a helper command.

What it does not do: `Read` is not confined to the workspace, and
administrator-managed settings, including managed hooks, still apply.

## What is covered

| Launch | Covered |
|---|---|
| `coven run claude` with `--stream-json` or a one-shot prompt | Yes, in its arguments. |
| `coven run coven-code` with `--stream-json` or a one-shot prompt | Yes, with a Coven Code release after 0.9.2. Coven sets `COVEN_CLAUDE_POLICY` and the engine adds the arguments to its Claude Code backend. See [Engine version](#engine-version). |
| `coven run claude --write-scope <file>` | No change. That launch already loads no settings files and carries its own rules. The owner can extend its sandbox; see [Owner grants for scoped writes](#owner-grants-for-scoped-writes). |
| Interactive terminal launches, including the bare `coven` engine | No change. A person can answer a prompt there, and an interactive engine can change its permission while it runs. |

`COVEN_CLAUDE_POLICY` holds a JSON object:

```json
{
  "version": 1,
  "settingsFile": "<COVEN_HOME>/policy/claude-settings.json",
  "readOnlySettingsFile": "<COVEN_HOME>/policy/claude-settings-read-only.json",
  "settingSources": "project",
  "addDirs": ["/work/attachments"],
  "mcpConfigFile": "<HOME>/.claude.json"
}
```

The paths are absolute, and `mcpConfigFile` may be `null`. The object names no
permission mode: the engine already passes each turn's own mode to Claude Code,
so exactly one `--permission-mode` reaches it. The engine gives a read-only
turn `readOnlySettingsFile` and every other turn `settingsFile`. An engine that
reads the variable and cannot apply the object in full, including a field it
does not know, refuses the turn and says to update Coven and the engine
together. It does not start Claude Code without the policy.

## Engine version

The engine reads `COVEN_CLAUDE_POLICY` in Coven Code releases after 0.9.2
([OpenCoven/coven-code#468](https://github.com/OpenCoven/coven-code/pull/468)).

Coven Code 0.9.2 and earlier ignore the variable. Such an engine starts Claude
Code with the turn's permission mode and without `--settings` or
`--setting-sources`, so the operator's and the workspace's Claude settings
apply as they did before the policy existed, and the allow list and the
refusals above do not. Coven sets the variable for every covered launch, and
the turn is not refused.

`coven engine status` prints the installed engine's version. The `claude`
harness does not depend on the engine: Coven passes it the arguments itself.

## Provisioning and migration

The policy is compiled into `coven`. The first covered launch after an install
or update writes it to `<COVEN_HOME>/policy/claude-settings.json`, and its
read-only form to `claude-settings-read-only.json` beside it, and prints one
line on stderr for each. Later launches compare the files with the compiled-in
content and leave them alone when they match, so an edited or outdated copy is
replaced. The first launch of a read-only main-session scope adds
`claude-settings-read-only-scope.json` in the same way.

A run with `--fast-mode` uses a copy of whichever file applies, with
`"fastMode": true` added and every rule the same: `claude-settings-fast.json` or
`claude-settings-read-only-fast.json`. Only such a run writes them. A
`--write-scope` run adds the same key to its own settings.

There is nothing to migrate by hand. An operator's own Claude settings files
are not edited or removed. Covered launches stop reading them.

To change the policy, edit the file in this repository and release Coven.

## What still applies besides the policy

- **The workspace's checked-in `.claude/settings.json`**, together with its
  `AGENTS.md`, `CLAUDE.md` and `.claude/rules`. Claude Code loads instructions
  and that settings file from the same source, and an empty source list drops
  the instructions too. The workspace file can add deny rules and hooks. It
  cannot undo a policy deny, and its allow rules add nothing under full access.
  A read-only main-session scope refuses to start if that file has hooks.
- **Administrator-managed settings.** They rank above `--settings`, and Coven
  respects them.

What a covered launch no longer loads: the operator's hooks, plugins and
permission rules from `~/.claude/settings.json`, and anything in a workspace's
`settings.local.json`. MCP servers that a plugin provides go with the plugin.
MCP servers in the operator's Claude config file and account connectors stay,
except that a read-only launch refuses their tools and a read-only main-session
scope does not load them.

Claude Code's own config directory is not moved. `CLAUDE_CONFIG_DIR` relocates
sign-in and session history as well as settings, so changing it would sign the
operator out and break resuming existing chats.

## Owner grants for scoped writes

A `--write-scope` launch loads no settings files, so a familiar's sandbox is
exactly its scope. To widen it for one need without touching every Claude
session on the machine, the owner can create
`$COVEN_HOME/claude-owner-grants.json` (#1834):

```json
{
  "version": 1,
  "allowWrite": ["/path/to/your-home/Library/Developer/Xcode/DerivedData"],
  "allowRead": ["/path/to/your-home/.npmrc"],
  "allowMachLookup": ["com.apple.CoreSimulator.CoreSimulatorService"],
  "excludedCommands": ["git worktree remove -- /path/to/repo/.worktrees/*"]
}
```

Every key is optional except `version`. Coven merges them into that launch's
`--settings`: `allowWrite` paths join `sandbox.filesystem.allowWrite` and
`allowRead`, `allowRead` paths join `sandbox.filesystem.allowRead` only,
`allowMachLookup` becomes `sandbox.network.allowMachLookup`, and
`excludedCommands` becomes `sandbox.excludedCommands`. It never changes
`sandbox.enabled`, `failIfUnavailable`, `autoAllowBashIfSandboxed` or
`allowUnsandboxedCommands`, or the permission rules.

The file is the owner's, so Coven refuses the launch rather than ignore a bad
one. It refuses when the file:

- is a symlink or not a regular file, is not owned by the user running Coven,
  or is group- or world-writable;
- sits inside any folder the launch can write, where a familiar could have
  written it (keep `COVEN_HOME` outside every granted folder; Cave grants it
  read-only);
- has unknown keys, a relative or missing path, a path that covers
  `COVEN_HOME` or a protected root, a mach service name with a wildcard, or an
  excluded command whose first word is a wildcard, a shell or an interpreter.

An absent file changes nothing.

### What a scoped shell can read

Shell commands cannot read your home folder, except the folders granted to the
launch, Claude's shell snapshots and common tool folders such as `~/.cargo/bin`
and `~/.nvm` (#2311). Credentials beside those tools stay closed. If a command
reports `Operation not permitted` for a file it needs, grant the project in Cave
or add the exact file or folder to `allowRead`.

`allowRead` accepts a file or a folder. It must exist and be its real location,
not a link, and it cannot cover the whole home folder. These are left closed
because they hold secrets, so opening one gives it to every scoped familiar:

| Need | Path |
|---|---|
| npm registry sign-in | `~/.npmrc` |
| `gh` settings, and its token if it is stored in a file | `~/.config/gh` |
| Tokens kept in the macOS login keychain, which `gh` and git often use | `~/Library/Keychains` |

A dotfile that is a link, such as a `~/.gitconfig` managed by a dotfiles
repository, is not opened automatically.

Choose excluded commands with care. A matching command runs with no
filesystem or network limits, and matching is on the command text, so a
pattern like `git fetch *` also matches `git fetch --upload-pack=<program>`.
List only exact commands that cannot run repository code. `git worktree
remove` and `git worktree unlock` run no hooks. `git commit`, `git worktree
add`, `git checkout` and `xcodebuild` all can (hooks, build-phase scripts).
Keep build tools sandboxed and give them `allowWrite` and `allowMachLookup`
instead. A chained command, a `cd`, a redirect or a `$(...)` keeps the whole
call sandboxed.

## Managed settings, for administrators

Coven does not write Claude Code's managed settings: they apply to every Claude
Code session on the host, including work outside Coven, and need administrator
rights. An organization that wants a floor no user can lower can deploy one
itself. Claude Code reads it from:

| Platform | Path |
|---|---|
| macOS | `/Library/Application Support/ClaudeCode/managed-settings.json` |
| Linux and WSL | `/etc/claude-code/managed-settings.json` |
| Windows | `C:\Program Files\ClaudeCode\managed-settings.json` |

Each location also reads drop-in files from a `managed-settings.d/` directory
beside it. Policy delivered by MDM or from the organization's Claude console
takes precedence over these files unless the managed settings opt into merging.
