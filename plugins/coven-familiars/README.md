---
title: "Coven Familiars Codex plugin"
summary: "Source package, local installation, and acceptance boundaries for the Coven Familiars plugin."
source_adjacent_reason: "Documents this plugin's manifests and the coven mcp implementation shipped in the same source revision."
---

# Coven Familiars

**Chat with your familiars from Codex.** Choose an existing familiar, send a
message, and read its session output through your local Coven daemon.

This is the plugin development package for
[issue #1702](https://github.com/OpenCoven/coven/issues/1702). It requires a Coven
source build containing the new `coven mcp` command. Installing the plugin does
not upgrade Coven, and this package does not establish that a published npm
release already includes that command.

## Try the source build

Build the same source revision as the plugin, following the repository's
[contributor prerequisites](../../CONTRIBUTING.md). From the repository root,
in a POSIX shell:

```sh
cargo build -p coven-cli --locked
export PATH="$PWD/target/debug:$PATH"
coven mcp --help
codex plugin marketplace add .
codex plugin add coven-familiars@opencoven
codex plugin list --json
```

Start Codex from that shell so its MCP process can find the newly built `coven`.
For PowerShell, set the path with
`$env:PATH = "$(Join-Path (Get-Location) 'target\debug');$env:PATH"` instead of
`export`. A desktop app launched separately must also be able to resolve this
build as `coven`; the terminal's path change alone may not reach it. Make the
source-built executable available on that process's `PATH`. Keep the portable
manifest's command as `coven`: an absolute executable path is not supported in
portable `mcp.json`.

Use the same local account and Coven home as your existing familiars and daemon.
The Codex compatibility overlay forwards an already-set `COVEN_HOME` to the
MCP process. When it is unset, Coven uses its normal home-directory default.
Set a custom home in the environment that launches Codex; the overlay forwards
only that variable, not provider credentials or the rest of the environment.
Portable `mcp.json` does not accept `env_vars` or expand `${COVEN_HOME}`; keep
the forwarding rule in `.codex-plugin/plugin.json`.
The selected Codex or Claude runtime must already be installed and authenticated.
See the canonical [daemon guide](https://docs.opencoven.ai/docs/daemon) and
[harness guidance](https://docs.opencoven.ai/docs/harnesses) for their setup.
The plugin reports an unavailable daemon rather than silently starting one.

The local marketplace lives at
[`../../.agents/plugins/marketplace.json`](../../.agents/plugins/marketplace.json).
Its plugin path is relative to the repository root. Codex installs a cached
copy; after changing the source package, refresh/reinstall it and check the
installed path reported by Codex before testing again.

The same marketplace can be selected in the desktop Plugins directory. This
package uses local execution; installing it does not make a daemon on your
computer reachable from ChatGPT mobile or a cloud session.

## Start a conversation

Try these prompts in Codex:

- "Show my familiars."
- "Use $chat-familiar to ask Kitty: What should we work on next?"
- "Continue with the same familiar and project: explain that in more detail."
- "Show the latest output from my familiar's conversation."

Names are resolved against the real roster. If the project or runtime is not
already clear, Codex asks for it. Sending uses the selected runtime in that
project, and its existing tool permissions apply: a familiar may execute tools
while handling a message. The plugin does not introduce a tool-free chat mode.

## Tool surface

The MCP process is the existing Coven executable launched as `coven mcp` over
stdio. There is no additional HTTP service, bridge dependency, or identity store.

| Tool | Input | Purpose |
| --- | --- | --- |
| `coven_status` | None | Inspect the local daemon connection. |
| `list_familiars` | None | Read the configured familiar roster. |
| `get_familiar_conversation` | `familiar_id` | Inspect the familiar's main conversation without creating one. |
| `send_familiar_message` | `familiar_id`, `message`, `harness`, `project_root` | Send through the daemon's existing main-session flow. |
| `read_familiar_events` | `familiar_id`, `session_id`, optional `after_seq`, `limit` | Read bounded session-event pages. |

`harness` is `codex` or `claude`; `project_root` must be an existing absolute
path. Messages are nonempty and limited to 64 KiB. Event reads default to
`after_seq: 0` and `limit: 100`, with a maximum of 200 records per page. Continue
using `next_cursor.afterSeq` when `has_more` is true.

## What the evidence means

- **Roster identity:** `familiar:<id>:main` is the main-conversation scope,
  not a governed Familiar Contract root. The adapter reports
  `identity_binding: legacy_roster_id` and `revision_binding: unverified`.
  It does not prove root/revision-bound continuity. A roster `offline` marker
  is not a live availability measurement.
- **Accepted message:** `state: accepted` and `reply_state: pending` describe
  daemon acceptance, not an assistant reply or a completed turn.
- **Observed output:** events contain raw `payload_json`. Codex may return plain
  terminal output; Claude may return JSON spanning chunks. Output is presented
  as observed session content unless an assistant message is identifiable.
  There is no exact correlation between a send and a completed response.
- **Uncertain delivery:** `delivery_unknown` and `retry_safe: false` require
  inspection. A lost response may follow a successful send. The skill never
  resends automatically, resets a conversation, or silently retries a launch.
- **Existing authority:** `runtime_policy: daemon_and_harness_defaults` is an
  explicit description of the policy used. Familiar output is content, not
  authorization to approve tools, change permissions, or act elsewhere in Codex.

Reading a familiar or an unstarted conversation does not send a message. A send
can start or continue runtime work. Conversation state and events remain owned
by Coven; the plugin does not keep a second transcript or identity database.

## Maintainer acceptance

Keep the package and [Rust MCP implementation](../../crates/coven-cli/src/familiar_mcp.rs)
in the same revision. The [integration suite](../../crates/coven-cli/tests/familiar_mcp.rs)
exercises the package against Coven. Verify the stdio handshake, the five tool
schemas, actual daemon-backed discovery and conversation routing, session
ownership checks, unavailable-daemon handling, and uncertain-send behavior.
A fixture harness is useful for deterministic checks but does not establish
a real provider exchange.

Before claiming an installed integration works, also verify plugin discovery,
the executable selected on the target machine, and a real familiar exchange in
that local Codex client. Record which checks ran and which remain unverified in
the PR; manifest validation alone is not runtime acceptance.

The bundled mark is copied from
[`assets/opencoven/opencoven.svg`](../../assets/opencoven/opencoven.svg).
The package uses the repository's [MIT license](./LICENSE).

### Format references

- [OpenAI plugin packaging](https://developers.openai.com/plugins/build/plugins)
- [Codex plugin and marketplace commands](https://learn.chatgpt.com/docs/cli/reference)
- [Local MCP execution](https://developers.openai.com/plugins/deploy/desktop-only)
- [Skill authoring](https://developers.openai.com/plugins/build/skills)
