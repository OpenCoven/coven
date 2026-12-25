---
summary: "Experimental Antigravity CLI adapter recipe for running Google's `agy` coding-agent CLI through Coven."
read_when:
  - Installing the Antigravity CLI adapter
  - Reviewing Antigravity CLI launch, permission, and session behavior
  - Choosing a model or reasoning effort for an Antigravity CLI run
title: "Antigravity CLI (experimental)"
description: "Install and use Coven's experimental opt-in adapter recipe for Google's Antigravity CLI (`agy`) without promoting it to a bundled default harness."
source_adjacent_reason: "Tracks the experimental Antigravity CLI adapter recipe and its argv contract implemented in harness.rs."
---

The [Antigravity CLI 0.1.0 registry entry](https://github.com/OpenCoven/coven-runtimes/blob/main/registry/runtimes/agy/0.1.0.json) defines an **experimental opt-in recipe**. Coven leaves it out of the default harness set. Install it with `coven adapter install agy`. The recipe stays experimental until the [maturity checklist](#current-maturity) is complete.

Coven does not embed or fork the Antigravity CLI. It launches the installed,
unmodified `agy` binary in its documented headless mode. A plain `coven run agy`
reads the text response. A stream session reads `agy`'s documented event stream,
so tool calls and token usage are visible. Coven never reads, stores, or
forwards Google credentials.

The Coven harness id is `agy`; the executable is `agy`.

## Google's terms

Read this before you opt in. Google's
[Antigravity Additional Terms](https://antigravity.google/terms) and
[FAQ](https://antigravity.google/docs/faq) permit running the unmodified
Antigravity CLI in headless mode and calling it from another harness. They
prohibit using Antigravity credentials outside the official runtime, using the
harness as a raw model proxy, and sharing or pooling an individual entitlement.
This recipe stays inside the permitted use: it starts your own `agy` with your
own sign-in.

Replies on Google's developer forum in October 2026, written as policy answers,
say that launching `agy` from another tool is not allowed on consumer plans. The
published FAQ does not contain that restriction. Coven cannot settle the
difference. You are responsible for the terms of your own plan; if in doubt, use
an API key or an enterprise plan as Google's FAQ describes.

## Install

<Steps>
  <Step title="Install and sign in to the Antigravity CLI">
    ```bash
    curl -fsSL https://antigravity.google/cli/install.sh | bash   # macOS / Linux
    irm https://antigravity.google/cli/install.ps1 | iex          # Windows PowerShell
    ```

    These are the official installers from the
    [Antigravity CLI getting-started guide](https://antigravity.google/docs/getting-started?tab=cli).
    Then run `agy` once in a terminal and sign in. Headless runs reuse that
    cached sign-in.
  </Step>
  <Step title="Install the experimental Coven recipe">
    ```bash
    coven adapter install agy
    coven adapter doctor agy
    ```

    The first command writes the versioned recipe to
    `COVEN_HOME/adapters/agy.json`. Coven loads only the exact canonical recipe
    bytes.
  </Step>
  <Step title="Run a project-scoped session">
    ```bash
    cd /path/to/project
    coven run agy "what is in this project?"
    ```

    Without `--permission`, `agy` uses its own default mode, which lets shell
    commands run and is wider than `full`. See [Permissions](#permissions)
    before asking for edits.
  </Step>
</Steps>

`coven adapter doctor agy` checks that `agy` is on `PATH` and probes
`agy login --status` (exit `0` = signed in, exit `1` = signed out, without
capturing or logging output). If you are signed out, run `agy login` and retry.

## Native chat

With the experimental recipe installed, start `coven tui --native` in your project. Press Tab and select Antigravity or enter `/agent agy`. A message starts a live session and subsequent messages use the same process. F3 opens Sessions. Select a session to review it. An editable follow-up from review requires the same active conversation. After stopping the process or exiting chat, start a new conversation.

Native chat requests `launchPolicy` with `approval` set to `never` and `sandbox` set to `read-only` over local owner IPC. This applies the file-write and shell-command deny rules described below. A daemon that cannot apply this policy must reject the launch. Chat also disables slash-command expansion in `agy`. These choices apply to native chat only.

For one edit, enter `/work <task>` in an idle Antigravity chat. Review the project and requested access. If Cast needs separate confirmation, `accept` advances to the access review. Type `work` to authorize the edit, or press Esc to cancel. This starts a fresh stream using `--mode accept-edits` with `command(*)` denied. The daemon closes input after the initial prompt and refuses further input to the edit stream. A subsequent chat message returns to the read-only conversation. The edit grant relies on the harness's file policy and does not provide an operating-system sandbox.

## Adapter contract

| Coven behavior | Antigravity CLI argv |
|---|---|
| One-shot prompt | `--output-format text --disable-slash-commands --print=<prompt>` |
| Interactive prompt | `--prompt-interactive=<prompt>` |
| Stream turn (`coven run agy --stream-json`) | `--output-format stream-json --disable-slash-commands --print=<prompt>` |
| Stream session (chat, daemon) | `--output-format stream-json --input-format stream-json --disable-slash-commands`, prompts on stdin |
| Model selection | `--model <slug>`, with any provider prefix removed (`google/gemini-4-neon` becomes `gemini-4-neon`) |
| `--think` | `--effort high` (omitted when `--model` already fixes effort or names Orchestrator) |
| `--speed fast`, `balanced`, `thorough` | `--effort low`, `medium`, `high` (omitted when `--model` already fixes effort or names Orchestrator) |
| Additional directory | `--add-dir <dir>`, repeated per directory |
| Familiar identity | No flag. Coven prepends the identity line to a one-shot prompt. A stream session does not carry it yet. |
| Session continuity | `coven run agy --stream-json` stores `agy`'s reported `conversation_id` on the session record; `coven run agy --continue <id>` resumes it via `--conversation <id>`. |

The prompt is bound to `--print` with `=` and is the final argv entry.
`agy` rejects a stray positional argument, so a prompt cannot follow `--`. The
`=` form keeps a prompt that begins with `-` as the prompt. Coven launches the
executable directly and never builds a shell command string.

In text output mode `agy` prints the response on stdout and sends errors,
progress, and permission notices to stderr.

## Tool calls and reasoning

In stream mode `agy` prints its own `stream-json`: one `init` event, a
`step_update` per step, and one `result` per turn. Coven translates those
lines into the stream frames its chat, daemon, and `--stream-json` consumers
already read, so nothing downstream is specific to `agy`:

| `agy` event | Coven stream frame |
|---|---|
| `init` | `system` / `init`, with `agy`'s conversation id, tools, and permission mode |
| `step_update`, `tool` step | `assistant` frame with a `tool_use` block (tool name and parameters), then a `tool_result` frame when the step ends. A step that ends in `ERROR` (a failed or denied call) is marked `is_error`, with `agy`'s error type and message |
| `step_update`, `agent_response` step | one `assistant` text frame when the step finishes |
| `step_update`, `user_input`, `checkpoint`, `system_message` or `finish` step | nothing |
| `result` | `result`, with the response, `is_error`, the error and `finished_reason` when `agy` gives them, the turn count, the turn's token usage, and `permission_denials` |

Chat shows each tool call as it is reported and surfaces a failed one. In
`coven run agy --stream-json`, `harness_session_id` is `agy`'s conversation
id.

**Reasoning text is not available.** `agy` does not put the model's reasoning
in its stream. It reports a thinking-token count, which Coven carries as
`usage.thinking_tokens` on `assistant` and `result` frames. No flag makes
`agy` print the reasoning itself.

Native chat opts in to incremental text with `streamText`. A partial response is provisional until the completed assistant frame replaces it. Other stream consumers receive text per finished step. Coven drops unrecognized steps. The `coven run agy --stream-json-input` command still refuses stdin turns.

The translation follows Google's
[headless documentation](https://antigravity.google/docs/cli/headless) and is
tested against captures of a signed-in `agy` 1.5.27 in
`crates/coven-cli/tests/fixtures/agy/1.5.27/`. Those captures show:

- **Cancel.** On SIGINT or SIGTERM `agy` exits 1 within a second and ends the
  turn with `error: interrupted` and `finished_reason: interrupted`. The text
  streamed so far is shown before the `result` frame.
- **Print timeout.** `--print-timeout` ends the turn with exit status 3,
  `finished_reason: print_timeout` and a partial response. `agy` reports zero
  token usage for that turn, so Coven reports none.
- **Denied actions.** A permission a headless run cannot ask for fails the
  tool step and leaves the turn `SUCCESS`. `agy`'s `denied_actions` become
  `permission_denials`, each with the permission (`write_file`, `command`)
  and its display name. A zero exit does not mean every step ran.
- **Parallel calls.** When one of several tool calls in a turn is denied,
  `agy` does not run the calls after it, yet reports them `DONE`. Their
  `tool_result` frames are not proof that they ran.
- **Usage.** `agy`'s `result` counts tokens for the whole conversation. The
  `result` frame carries the turn's own usage: the sum of its finished steps,
  so a chat's turns add up correctly.

## Models

```bash
coven adapter models agy
coven adapter models agy --json
coven run agy --model gemini-4-neon-high "what is in this project?"
```

`coven adapter models agy` runs `agy models` and prints the slugs your
signed-in account can use. Coven asks `agy` every time and keeps no list of its
own, so new and retired models appear as soon as `agy` reports them. If you are
not signed in, `agy`'s own message is shown and the command exits non-zero.

`agy models` prints one model per line: the id, a tab, and a label. Its
progress line goes to stderr. The list depends on the account and changes
without an `agy` release. When signed out, `agy models` fails at once with a
sign-in message, which makes it a faster sign-in check than a turn.

`agy` refuses an unknown `--model` with exit status 1; it does not fall back
to another model. `--model` also takes a model family, the id without its
effort suffix (`gemini-4-neon`), or a label.

## Thinking and speed

`coven run agy --think` and `--speed` set `agy`'s reasoning effort through
`--effort`. `agy` accepts `low`, `medium`, `high`, `xhigh`, and `max`,
depending on the model. Coven's flags reach `low`, `medium`, and `high`. For
`xhigh`, pick a model slug that names it, such as `gemini-4-neon-xhigh`.

Pair `--think` or `--speed` with a model family, such as
`--model gemini-4-neon --think`. An effort-suffixed id already fixes its effort
(and `agy` exits 1 when `--effort` contradicts it), and Orchestrator models
refuse `--effort` altogether, so Coven omits `--effort` when `--model` already
names an effort suffix (`-low`, `-medium`, `-high`, `-xhigh`, `-max`) or an
Orchestrator model.

`agy` has no speed or service-tier setting. `--speed` changes effort, not
priority.

These flags apply to `coven run`. Sessions started from chat or the API carry
the model but not an effort level, as for every other harness.

## Permissions

| Coven policy | Antigravity CLI mapping |
|---|---|
| `full` | `--mode accept-edits` |
| `read-only` | `--settings={"permissions":{"deny":["write_file(*)","command(*)"]}}` |
| omitted | No permission argument. `agy` uses its own default mode. |

These were tested with a signed-in `agy` 1.5.27 on macOS, one action per turn:

| Configuration | Edit in the workspace | Edit in an `--add-dir` | Edit elsewhere | Shell command |
|---|---|---|---|---|
| `full` (`--mode accept-edits`) | runs | runs | denied | denied |
| `read-only` (deny rules) | denied | not tested | not tested | denied |
| omitted | runs | runs | denied | runs, and can write anywhere |

**`full` does not run shell commands.** `accept-edits` approves file edits in
the workspace and every `--add-dir`, and denies everything else, including
every command. Coven does not use `--dangerously-skip-permissions`, which also
allowed edits outside the workspace, or `--sandbox`, under which a denied
command was retried outside the sandbox and succeeded.

**`read-only` denies file edits and shell commands.** Google documents no
read-only switch, so the mapping passes session-only deny rules. They held in
the test, and the denials did not appear in `denied_actions`. No verified rule
covers the browser, MCP, or other tools, so treat `read-only` as a restriction
on edits and commands, not a sandbox.

**Omitting `--permission` is wider than `full`.** `agy`'s default mode confines
file edits to the workspace but lets shell commands run, and those commands can
write anywhere the user can. Pass `--permission` explicitly.

A denied action fails only that tool call: the run exits with status 0, and a
turn that produced no text prints `jetski: no output produced` on stderr.

## Sessions

A chat keeps one `agy` stream process alive and sends each turn to it on stdin,
so turns in the same chat run share one `agy` conversation.

Across `coven run agy --stream-json` launches, Coven captures the `conversation_id`
`agy` reports in its stream and stores it on the session record. Passing
`coven run agy --continue <session-id>` resumes that conversation with
`--conversation <conversation-id>`. Native TUI chat sessions remain live-process
only and do not claim cross-launch resume.

`agy` scopes its own conversations to the working directory. Coven does not
pass `--continue`, so it never resumes one of your own `agy` conversations by
accident.

## Current maturity

This recipe covers:

- command construction for normal and `-`-prefixed prompts (unit-tested);
- `coven adapter install`, and an executable-presence check in
  `coven adapter doctor`;
- model, additional-directory, familiar-identity, and permission argv mapping
  (unit-tested);
- a plain `coven run agy` turn against a fake `agy` that records its argv
  (smoke-tested);
- stream translation in both directions, replayed against captures of a
  signed-in `agy` 1.5.27: tool calls, a failed and a denied call, parallel
  calls, a two-turn stdin session, a resume, a structured-output turn, cancel,
  print timeout, sign-in failure, and an unknown model;
- a two-turn daemon stream session against a fake `agy`;
- `--think`, `--speed`, and `coven adapter models agy`, with the real 1.5.27
  model listing and its signed-out failure;
- continuity across `coven run agy --stream-json --continue <id>` launches via
  captured `conversation_id` and `--conversation`, plus `agy login --status`
  probing in `coven adapter doctor agy` and `--disable-slash-commands` on
  headless launches;
- the `full`, `read-only` and omitted permission behavior in the table above,
  tested by hand against a signed-in `agy` 1.5.27 on macOS.

Not yet done, and required before this graduates past experimental:

- the same on Linux and Windows;
- familiar identity in stream sessions and stdin turns for `--stream-json-input`.

## Upstream references

- [Headless mode](https://antigravity.google/docs/cli/headless)
- [CLI commands](https://antigravity.google/docs/cli/reference)
- [Permissions](https://antigravity.google/docs/permissions?tab=cli)
- [Antigravity CLI releases](https://github.com/google-antigravity/antigravity-cli/releases)
