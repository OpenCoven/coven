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

Antigravity CLI 0.1.0 is an **experimental opt-in recipe**, not a bundled default
harness. Users opt in with `coven adapter install agy`; the recipe stays
experimental until the checklist under [Current maturity](#current-maturity) is
complete. It has no `coven-runtimes` registry entry yet.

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

    Without `--permission`, `agy` uses its own headless default, which is not
    the same as `full`. See [Permissions](#permissions) before asking for edits.
  </Step>
</Steps>

`coven adapter doctor agy` checks only that `agy` is on `PATH`. It does not
check that you are signed in. A headless run without a sign-in waits 60 seconds
for authentication, prints a login URL on stderr, and exits with status 1.

## Adapter contract

| Coven behavior | Antigravity CLI argv |
|---|---|
| One-shot prompt | `--output-format text --print=<prompt>` |
| Interactive prompt | `--prompt-interactive=<prompt>` |
| Stream turn (`coven run agy --stream-json`) | `--output-format stream-json --print=<prompt>` |
| Stream session (chat, daemon) | `--output-format stream-json --input-format stream-json`, prompts on stdin |
| Model selection | `--model <slug>`, with any provider prefix removed (`google/gemini-3.1-pro-high` becomes `gemini-3.1-pro-high`) |
| `--think` | `--effort high` |
| `--speed fast`, `balanced`, `thorough` | `--effort low`, `medium`, `high` |
| Additional directory | `--add-dir <dir>`, repeated per directory |
| Familiar identity | No flag. Coven prepends the identity line to a one-shot prompt. A stream session does not carry it yet. |
| Session continuity | Within one stream session only. Nothing resumes across launches. |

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
| `step_update`, `tool` step | `assistant` frame with a `tool_use` block (tool name and parameters), then a `tool_result` frame with the output, marked as an error when `agy` reports one |
| `step_update`, `agent_response` step | one `assistant` text frame when the step finishes |
| `result` | `result`, with the response, `is_error`, the turn count, and token usage |

Chat shows each tool call as it is reported and surfaces a failed one. In
`coven run agy --stream-json`, `harness_session_id` is `agy`'s conversation
id.

**Reasoning text is not available.** `agy` does not put the model's reasoning
in its stream. It reports a thinking-token count, which Coven carries as
`usage.thinking_tokens` on `assistant` and `result` frames. No flag makes
`agy` print the reasoning itself.

Response text arrives per finished step, not as it is typed. Steps Coven does
not recognize are dropped, not guessed at. `coven run agy --stream-json-input`
is refused: Coven does not forward stdin turns to `agy` from the command line
yet.

This translation follows Google's
[headless documentation](https://antigravity.google/docs/cli/headless). Only
the failure `result` line has been observed from the real binary; see
[Current maturity](#current-maturity).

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

`agy` refuses an unknown `--model` with a non-zero exit; it does not fall back
to another model.

## Thinking and speed

`coven run agy --think` and `--speed` set `agy`'s reasoning effort through
`--effort`. `agy` accepts `low`, `medium`, `high`, `xhigh`, and `max`,
depending on the model. Coven's flags reach `low`, `medium`, and `high`. For
`xhigh`, pick a model slug that names it, such as `gemini-4-neon-xhigh`.

`agy` has no speed or service-tier setting. `--speed` changes effort, not
priority; for a faster model, choose a Flash slug. Google documents that
`--effort` does not apply to the Orchestrator models.

These flags apply to `coven run`. Sessions started from chat or the API carry
the model but not an effort level, as for every other harness.

## Permissions

| Coven policy | Antigravity CLI mapping |
|---|---|
| `full` | `--dangerously-skip-permissions` |
| `read-only` | `--settings={"agentMode":"","toolPermission":"request-review","permissions":{"deny":["write_file(*)","command(*)"]}}` |
| omitted | No permission argument. `agy` uses its own headless default. |

**`full`** auto-approves every tool call, including file writes and command
execution, as Google documents for that flag.

**`read-only` is not verified against a signed-in account.** Google documents no
read-only switch, so the mapping passes session-only settings built from
documented pieces:

- Deny rules for every file write and every command. Google's docs say deny
  rules block an action in every mode and that `*` matches every target.
- The default agent mode with `request-review`, under which write, shell, web,
  and MCP tools need approval. A headless run cannot give approval, so `agy`
  soft-denies the call and tells the model.

`agy` 1.5.25 accepts this settings object; it rejects unknown keys and values
before sign-in. What the settings enforce during a real turn has not been
tested. Google does not document whether `write_file` covers every tool that
can write a file. Treat `read-only` as a best-effort restriction, not a
sandbox, until the live test under [Current maturity](#current-maturity) is
done.

**Omitting `--permission` does not mean `full`.** A headless `agy` run then
uses its `auto` mode where that mode is available: edits inside the project and
sandboxed commands run without asking. Writes outside the project and actions
`agy` considers risky are soft-denied. A soft-denied run still exits with
status 0 and prints a notice on stderr, so a zero exit does not mean every step
ran.

## Sessions

A chat keeps one `agy` stream process alive and sends each turn to it on stdin,
so turns in the same chat run share one `agy` conversation.

Nothing resumes across launches. `agy` cannot be given a conversation id up
front; it reports one in its stream, and Coven does not yet store that id for a
later `--conversation` resume. `coven run agy --continue <id>` is unsupported.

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
- stream translation in both directions, tested against the examples in
  Google's documentation, and a two-turn daemon stream session against a fake
  `agy`;
- `--think`, `--speed`, and `coven adapter models agy` (unit- and
  smoke-tested against a fake `agy`);
- flag parsing checked against the real `agy` 1.5.25 binary on macOS without a
  sign-in: every flag in the tables above parses, a stray positional is
  rejected, and an unauthenticated headless run exits with status 1 after its
  60-second wait. An unauthenticated stream run prints the failure `result`
  that Coven translates, and `agy models` prints its sign-in message.

Not yet done, and required before this graduates past experimental:

- an authenticated smoke test: one turn, `full`, `read-only`, and a write
  attempt under `read-only`;
- an authenticated stream turn that uses a tool, to confirm the real event
  stream matches the documented one, and an authenticated `agy models`;
- the same on Linux and Windows;
- continuity across launches, by storing the conversation id `agy` reports and
  resuming with `--conversation`;
- familiar identity in stream sessions, and stdin turns for
  `--stream-json-input`;
- a `coven-runtimes` registry entry with these recipe bytes.

## Upstream references

- [Headless mode](https://antigravity.google/docs/cli/headless)
- [CLI commands](https://antigravity.google/docs/cli/reference)
- [Permissions](https://antigravity.google/docs/permissions?tab=cli)
- [Antigravity CLI releases](https://github.com/google-antigravity/antigravity-cli/releases)
