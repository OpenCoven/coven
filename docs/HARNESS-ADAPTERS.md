---
title: "Harness adapter guide"
summary: "How Coven harness adapters work, how external adapters graduate, and why OpenClaw/Hermes should not be hardcoded into the daemon."
read_when:
  - Reviewing supported harness behavior
  - Evaluating a future harness adapter
description: "How Coven harness adapters work, how external adapters graduate, and why OpenClaw/Hermes should not be hardcoded into the daemon."
source_adjacent_reason: "Defines adapter declarations and executable negotiation implemented alongside harness.rs and run_budget.rs."
---

# Harness adapter guide

Coven should treat every harness as an adapter. The daemon ships a small bundled compatibility adapter set, but no harness should become privileged runtime logic. Adapters outside that set enter through the same adapter contract and maturity checklist.

| Maturity | Members | Install direction |
| --- | --- | --- |
| Bundled compatibility default | Codex, Claude Code, GitHub Copilot CLI | Install the harness; no Coven recipe. |
| Trusted opt-in recipe | Hermes 1.0.3, OpenCode 0.1.1 | Install the upstream CLI, then its named Coven recipe (for example, `coven adapter install hermes`). |
| Experimental opt-in recipe | Grok Build 1.0.0, Antigravity CLI 0.1.0 | Install the upstream CLI and recipe; the promotion checklist remains open. |
| Future adapter direction | Aider, Gemini, Cline, custom | No bundled or trusted-recipe claim. |

The goal is a harness-neutral runtime:

- Coven owns project-root validation, PTY supervision, session ids, event replay, and local socket policy.
- The adapter owns how to detect and invoke one external CLI.
- Provider auth, model/provider config, tools, skills, and memory stay inside that external harness.
- Clients can discover supported adapters with `coven adapter list` instead of hard-coding "Codex vs Claude" assumptions.

The runner-to-adapter wire and lifecycle boundary is now specified separately
as [the versioned adapter contract](reference/adapter-spec.md). Manifest data
describes invocation; the contract defines how an adapter proves capability,
input, output, terminal state, cancellation, and error behavior without
depending on embedded runner internals.

## Current adapter shape

A Coven harness adapter defines:

- stable Coven harness id;
- user-facing label;
- executable name to detect on `PATH`;
- prompt argument shape for interactive mode;
- prompt argument shape for non-interactive mode;
- install/authentication hint for `coven doctor`; and
- optional **declared behavior**: `model_id_transform`, `capabilities`,
  `sandbox`, `stream_args`, and `continuity_args` (the
  [coven-runtimes](https://github.com/OpenCoven/coven-runtimes) manifest
  additions — see below).

The current implementation expects the prompt to be the final command argument after any fixed prefix args — either as a positional behind `--`, or bound to a declared `prompt_flag` (`--flag=<prompt>`) for harnesses with no positional prompt slot. Keep that invariant unless the adapter explicitly documents a safer stdin or protocol mode.

## External adapter rule

New harnesses should not be added as one-off special cases across the daemon, TUI, docs, OpenClaw plugin, and package READMEs. Add a reusable adapter description first, then wire the daemon and clients against that description.

For now, Codex, Claude Code, and GitHub Copilot CLI remain the bundled compatibility defaults. Additional harnesses can be tested through explicit adapter manifests.

Load one manifest file:

```json
{
  "adapters": [
    {
      "id": "example",
      "label": "Example Harness",
      "executable": "example",
      "interactive_prompt_prefix_args": [],
      "non_interactive_prompt_prefix_args": ["run", "--quiet"],
      "install_hint": "Install Example Harness and make sure `example` is on PATH.",
      "system_prompt_flag": null
    }
  ]
}
```

```sh
export COVEN_HARNESS_ADAPTER_MANIFEST=/path/to/adapters.json
coven adapter list
coven adapter doctor example
```

Load every `*.json` manifest in one or more directories:

```sh
export COVEN_HARNESS_ADAPTER_DIRS="$HOME/.coven/adapters:$HOME/.config/coven/adapters"
coven adapter list --json
```

Coven does not auto-discover adapter manifests from `COVEN_HOME`, `~/.coven`, or `$XDG_CONFIG_HOME`. External manifests are trusted code-launch configuration, so operators must opt in with `COVEN_HARNESS_ADAPTER_MANIFEST` or `COVEN_HARNESS_ADAPTER_DIRS`.

The prompt is appended as the final command argument after the configured prefix args (bound to the declared `prompt_flag` when the adapter has one). Adapter ids must be lowercase and must not collide with built-in ids. Executables are names only, not shell strings or paths.

Because the prompt is appended as an argument, the manifest must not be able to name something that treats an argument as code. Two rules enforce that:

- **The executable may not be a shell or language interpreter** (`sh`, `bash`, `zsh`, `python`, `node`, `perl`, `env`, `powershell`, …, matched case-insensitively and ignoring a `.exe` suffix). `sh -c <prompt>` would execute prompt text, so the name is rejected outright regardless of the argv declared beside it.
- **Neither prompt-prefix vector may contain a prompt-evaluating flag** (`-c`, `-e`, `--eval`, `--command`, `/c`). These are the argv the prompt is appended to.

Both checks are scoped to those two concerns. `-c` stays legal everywhere else — `model_arg_template: "-c model={model}"` is Codex's documented config-override form and keeps working, because a non-interpreter executable does not evaluate its arguments.

### Declared capabilities, sandbox, and stream args

A manifest adapter can additionally declare what it *can do*, using the same
fields as the [coven-runtimes](https://github.com/OpenCoven/coven-runtimes)
manifest spec (the manifest shape is a backward-compatible superset — legacy
adapters deserialize unchanged with everything off):

```json
{
  "adapters": [
    {
      "id": "example",
      "label": "Example Harness",
      "executable": "example",
      "interactive_prompt_prefix_args": [],
      "non_interactive_prompt_prefix_args": ["--print"],
      "install_hint": "Install Example Harness and make sure `example` is on PATH.",
      "capabilities": { "stream": true, "preassigned_session_id": true },
      "sandbox": { "flag": "--permission-mode", "full": "bypass-permissions", "read_only": "plan" },
      "stream_args": {
        "prefix_args": ["--print", "--input-format", "stream-json", "--output-format", "stream-json"],
        "session_id_flag": "--session-id",
        "resume_flag": "--resume"
      },
      "continuity_args": {
        "init_prefix_args": ["--print"],
        "resume_prefix_args": ["--print"],
        "session_id_flag": "--session-id",
        "resume_flag": "--resume"
      }
    }
  ]
}
```

- `capabilities.stream` + `stream_args` let the daemon drive the adapter in
  long-lived stream-json mode, exactly like the bundled Claude adapter (which
  declares the same fields internally). `stream` requires `stream_args`;
  `stream_args` without `stream` is rejected as dead config.
- `capabilities.preassigned_session_id` requires a session id flag in either
  `stream_args` or `continuity_args`.
- `continuity_args` tells one-shot non-interactive runs how to initialize or
  resume an upstream conversation. `session_id_flag` is only valid when
  `capabilities.preassigned_session_id` is true; resume-only adapters can omit
  it and use `resume_prefix_args` to place the resumed session id as a
  positional argument.
- `sandbox` maps `coven run --permission <full|read-only>` to the harness's
  native flags. Two forms: a single `--flag value` pair per policy (shown
  above), or an argv list per policy for boolean/multi-token permission flags:
  `{ "full_args": ["--allow-all"], "read_only_args": ["--deny-tool", "write"] }`.
- `stream_protocol` (alias `streamProtocol`) names the wire format a stream
  adapter speaks. Omit it for Claude-shaped `stream-json`. The only other
  value is `agy-stream-json`, the Antigravity CLI's `event`-keyed protocol:
  Coven translates it at the process pipes into the Claude-shaped frames every
  stream consumer reads, and translates user turns the other way. It requires
  `capabilities.stream`. A one-shot `coven run <id> --stream-json` passes the
  prompt behind the adapter's `prompt_flag` when it declares one.
- `effort_flag` (alias `effortFlag`) names the flag that takes a reasoning
  effort level. `coven run --think` forwards `[flag, "high"]`, and
  `--speed fast|balanced|thorough` forwards `low`, `medium`, or `high`. It
  requires `capabilities.think` or `capabilities.speed`. The bundled Claude,
  Copilot, and Coven Code adapters declare `--effort`; an adapter that
  declares no effort flag gets no argument and a warning.
- `models_command` (alias `modelsCommand`) lists the arguments that make the
  executable print its available models, one `<id>` or `<id>  <label>` per
  line (a tab, or two or more spaces, before the label). `coven adapter models <id>`
  runs it and prints the result; see [Adapter commands](#adapter-commands).
- `coven adapter list --json` includes the declared `capabilities` block for
  every bundled or manifest adapter, using the same field names as manifests.
- `add_dir_flag` (alias `addDirFlag`) names the harness's native flag for
  trusting an additional directory beyond its cwd. Each
  `coven run --add-dir <DIR>` repeats as `[flag, <dir>]` ahead of the prompt
  (the bundled Codex, Claude, engine, and Copilot adapters all declare
  `--add-dir`).
- `prompt_flag` (alias `promptFlag`) names a flag that carries the user
  prompt as its **value** for harnesses with no positional prompt slot (e.g.
  Copilot's `--prompt`, Hermes' `--query`). Coven appends the bound
  `--flag=<prompt>` form instead of `-- <prompt>`, so `-`-prefixed prompts
  stay data. `interactive_prompt_flag` (alias `interactivePromptFlag`)
  optionally overrides it for interactive launches only (Copilot opens its
  TUI with `--interactive=<prompt>` but exits after a `--prompt=<prompt>`
  run). Omit both and the prompt stays the final positional argument behind
  `--`.
- Adapters that declare none of this keep today's conservative behavior:
  one-shot launches only, `--permission` and `--add-dir` are warned no-ops.

Accepted, conformance-tested manifests for real runtimes live in the
[coven-runtimes canonical registry](https://github.com/OpenCoven/coven-runtimes).

This manifest path is for explicit integration work. It is not a public support claim for every adapter listed in a maintainer's local manifest, and it intentionally rejects generic shell/interpreter adapters such as `sh -c` because they would turn prompt text into executable code.

## Model selection (`coven run --model`)

`coven run --model <ID>` selects the model a harness runs on and forwards it to the harness's native flag. Clients such as Cave drive harnesses through `coven run … -- <prompt>` and pass `--model` ahead of the `--` separator (it is a normal option, so it always parses before the variadic prompt positional).

Two decisions clients must match:

- **Provider-prefix handling is adapter-declared.** Cave stores and sends a
  provider-qualified id (e.g. `openai/gpt-5.5`,
  `anthropic/claude-sonnet-4`). `model_id_transform` (camelCase alias
  `modelIdTransform`) selects `strip_provider` or `preserve`.
  `strip_provider`, the default for omitted legacy manifests, removes only the
  first non-empty `provider/` segment; `preserve` forwards the complete id.
  Codex, Claude, Copilot, and Grok strip. Coven Code, Hermes 1.0.3, and
  OpenCode 0.1.1 preserve.
- **`system.init` echo field — `model`.** When `--stream-json` is set, the
  `system.init` event carries the id **exactly as requested** on `--model`
  (provider-qualified form preserved), or `null` when no `--model` was passed.
  The echo is independent of the adapter's launch transform.

Every bundled harness declares `--model`. External adapters declare how they
take a model in the manifest:

- `model_flag` (alias `modelFlag`): a simple `--flag <value>` pair. Coven
  forwards `[flag, <transformed-model>]`.
- `model_arg_template` (alias `modelArgTemplate`): for anything else (e.g.
  Codex's config-override form `-c model=<value>`). The template is split on
  whitespace into argv tokens and every `{model}` placeholder is substituted
  with the transformed model id — no shell quoting. Takes precedence over
  `model_flag` when both are set.
- `model_id_transform` (alias `modelIdTransform`): `strip_provider` (default)
  or `preserve`. Declaring `preserve` without a nonblank `model_flag` or
  `model_arg_template` is rejected.

An adapter that declares **neither** field makes `--model` a **warned no-op** for that adapter: Coven prints a warning to stderr and continues the run rather than failing.

```json
{
  "adapters": [
    {
      "id": "example",
      "label": "Example Harness",
      "executable": "example",
      "interactive_prompt_prefix_args": [],
      "non_interactive_prompt_prefix_args": ["run", "--quiet"],
      "install_hint": "Install Example Harness and make sure `example` is on PATH.",
      "model_flag": "--model",
      "model_id_transform": "preserve"
    }
  ]
}
```

A code-backed adapter should still be shaped as data plus narrow translation functions. The adapter registry/manifest can describe:

- `id`, `label`, and `executable`;
- detection and setup hints;
- interactive, one-shot, and optional stream/resume argv;
- whether the adapter supports preassigned upstream session ids;
- whether the adapter has a dedicated system-prompt/identity flag;
- output expectations and known unsupported modes; and
- client compatibility notes for OpenClaw, CastCodes, and other consumers.

Do not promote a harness to public support by only adding it to `built_in_harness_specs()`. That makes the UI and docs look supported before the adapter contract is proven.

## Bundled compatibility adapters

The bundled compatibility adapters are Codex, Claude Code, and GitHub Copilot CLI. They are first-class supported user paths, not a model for hardcoding every future harness.

### Codex

- Harness id: `codex`
- Executable: `codex`
- Interactive prefix args: none
- Non-interactive prefix args: `exec --skip-git-repo-check --color never`
- Model flag: `--model` with `strip_provider`

Setup hint:

```sh
npm install -g @openai/codex
codex login
```

### Claude Code

- Harness id: `claude`
- Executable: `claude`
- Interactive prefix args: none
- Non-interactive prefix args: `--print`
- Model flag: `--model` with `strip_provider`

Setup hint:

```sh
npm install -g @anthropic-ai/claude-code
claude doctor
```

## First external integration: OpenClaw

OpenClaw is the first external integration boundary for Coven, but it is not a daemon-launched harness id. The external OpenClaw bridge plugin is an external OpenClaw ACP runtime bridge:

- OpenClaw registers ACP backend id `coven`.
- Generic bridge clients use the daemon-reported, platform-appropriate
  same-user local IPC endpoint (a Unix socket on Unix-like systems or an
  owner-only named pipe on Windows).
- OpenClaw chooses an ACP agent id, maps it to a Coven harness id, and launches a project-scoped Coven session.
- Coven validates the project root, harness id, session id, input, and kill requests.
- OpenClaw keeps responsibility for its own UI, chat/session routing, plugin lifecycle, and ACP bindings.

The current external OpenClaw plugin is a Unix-specific exception: its
trust-anchor validation requires a Unix socket, so this guidance does not claim
that plugin supports Windows. Future clients should consume the daemon's
platform-appropriate endpoint and adapter discovery, not import daemon
internals or require Coven to know OpenClaw internals.

## Adapter requirements

Before adding a new harness, confirm:

- the CLI can be detected safely on `PATH`;
- the prompt can be passed without shell interpolation;
- the process can run from a validated project cwd;
- output can be captured through PTY/session events;
- authentication stays in the harness provider's normal local flow;
- failure modes are understandable in `coven doctor`;
- tests cover command construction and missing executable behavior.

## Adapter commands

Use these commands to debug a machine that only has Codex, Claude Code, or a local manifest adapter installed:

```sh
coven adapter list
coven adapter list --json
coven adapter doctor
coven adapter doctor codex
coven adapter doctor claude
coven adapter models agy
coven adapter models agy --json
```

`coven adapter models <id>` asks the adapter's own CLI which models the
signed-in account can use, each time it runs: nothing is cached or bundled, so
the list is the harness's current answer. It works for an adapter that
declares `models_command` (today the Antigravity CLI recipe). Other adapters
report that they declare no model listing; pass a model id with
`coven run <id> --model <model>` instead. If the CLI is not signed in, its own
message is shown and the command exits non-zero. `--json` prints
`{"harness": "<id>", "models": [{"id": "...", "label": "..."}]}`.

`coven doctor` includes the same configured adapter set in its broader local runtime report.

## Adding a new adapter

1. Start with a research note in `docs/reference/future-harnesses.md` or a dedicated `docs/harnesses/<id>.md` page.
2. Document the exact CLI contract: install, auth/setup, interactive launch, one-shot prompt launch, quiet/programmatic output mode, resume/session behavior, and unsupported modes.
3. Add command-construction tests before changing user-facing docs to say the harness is supported.
4. Add `coven adapter doctor` / `coven doctor` detection and setup hints.
5. Add launch behavior behind the generic adapter path, not scattered string checks.
6. Add client compatibility notes for the OpenClaw bridge and any CastCodes surfaces that expose the harness.
7. Run a smoke test against a real install or clearly document that support is still research-only.

## What not to add yet

Avoid generic arbitrary command adapters until Coven has explicit policy and approval behavior for them.

Arbitrary commands are more dangerous than named harness adapters because they can blur the difference between "run a coding agent in this project" and "execute whatever string a client sent." Keep v0 narrow.

## Future harness evaluation checklist

For a candidate harness, document:

- install command;
- executable name;
- local auth flow;
- one-shot prompt command;
- interactive command;
- resume/session command, if any;
- non-interactive output mode;
- whether stdin prompt injection is needed;
- whether the CLI can disable color/control sequences;
- whether the CLI can avoid shell quoting hazards;
- known exit codes;
- minimum safe smoke test.

## Session identity mapping

Some harnesses have their own upstream session ids. Coven's session id remains the local runtime id.

If upstream ids become useful, store them as metadata rather than replacing Coven's own id. Clients should be able to rely on a stable Coven id for attach, events, archive, summon, and sacrifice.

## Suggested adapter maturity stages

1. **Research note** - document CLI shape and risks.
2. **Command construction tests** - prove argv construction is safe.
3. **Doctor detection** - add install/auth hints.
4. **Launch smoke** - prove a session can run in a temporary project.
5. **Attach/replay smoke** - prove events can be replayed.
6. **Client compatibility** - update CastCodes-facing docs and advanced-client integration tests.

Do not skip from research directly to public support.

```mermaid
flowchart LR
  S1["1. Research note\n(public CLI shape + risks)"] --> S2
  S2["2. argv construction tests\n(no shell, prompt last)"] --> S3
  S3["3. coven doctor detection\n(install + auth hints)"] --> S4
  S4["4. Launch smoke\n(temp project, fake creds)"] --> S5
  S5["5. Attach / replay smoke\n(events round-trip)"] --> S6
  S6["6. Client compatibility\n(CastCodes + advanced clients)"] --> Done(["Public support"])

  style S1 fill:#3D3547,stroke:#9A8ECD,color:#fff
  style S2 fill:#3D3547,stroke:#9A8ECD,color:#fff
  style S3 fill:#3D3547,stroke:#9A8ECD,color:#fff
  style S4 fill:#3D3547,stroke:#9A8ECD,color:#fff
  style S5 fill:#3D3547,stroke:#9A8ECD,color:#fff
  style S6 fill:#3D3547,stroke:#9A8ECD,color:#fff
  style Done fill:#9A8ECD,stroke:#D4B5FF,color:#1A1825
```

A harness skipping any stage is **not** ready for public support, even if it appears to work on a maintainer's machine.


## Finite model-round budgets

The built-in Coven Code adapter declares `run_budget: {"version":1,"flag":"--max-turns"}` in `coven adapter list --json`. This is an adapter declaration, not evidence that the installed engine supports it. Other harnesses and external adapters do not receive engine budget flags.

`coven run coven-code --max-turns N` accepts positive finite u32 values (1 through 4294967295). Before creating a run, Coven probes the actual resolved engine executable with its offline `--run-budget-capabilities` command and verifies the additive run-budget v1 contract. Missing, malformed or unsupported capabilities fail visibly; the value is never silently discarded or appended to prompt text. Forwarding places the native flag before the prompt delimiter on fresh, resumed, ordinary and stream-input launches. Runs that omit the option retain their existing engine defaults.

Valid run-budget v1 capabilities are cached atomically at `$COVEN_HOME/cache/engine-capabilities-v1.json` (private `0600` permissions on Unix, refusing symlinks/reparse points on both read and write) under a zero-TTL file-identity key covering the canonical executable path and platform stat fields (Unix device/inode/ctime/mtime/size; Windows `GetFileInformationByHandle` volume/index/size/timestamps). Coven re-validates the executable's identity before and after a live probe so mid-probe binary swaps are never persisted. Any cache miss, identity mismatch, symlink, corruption, or write error fails closed to a live probe without failing the run. Pass `--no-cache` on `coven run` or set `COVEN_NO_CAPABILITY_CACHE=1` to bypass the cache for diagnostics.

A round is an engine model dispatch and its tool batch, not a chat message, individual tool call, token, dollar or wall-clock allowance. Applied value, source and consumed rounds come from the engine result's `turn_budget` receipt. An explicit request requires a matching explicit receipt before Coven can report successful settlement. The existing one-shot successful result envelope may omit `is_error`; error and exhaustion results retain their explicit error envelope.

Coven preserves `outcome: "turn_budget_exhausted"`, `run_budget_version`, `turn_budget`, `num_turns` and authoritative `continuation` metadata on its terminal result. Exhaustion is unfinished work, even when a stream-input engine exits zero at EOF. Provider errors, cancellation and a nonzero process exit remain failures independent of the model receipt; a successful model receipt cannot erase a later process failure. Ordinary budgeted text runs use the same receipt-bearing protocol internally, render response text rather than JSON, and report the observed round count after settlement.

The engine session id is distinct from Coven's ledger session id. Coven records the engine id as the conversation identity and forwards it on `--continue`; it does not reconstruct tool history from text. Each resumed query receives a fresh finite allowance. A continuation receipt promises resumability only to the extent reported by the engine after persistence. Missing or mismatched engine sessions fail before new model work rather than creating a replacement conversation. Stop may terminate before persistence, so cancellation alone does not promise resumability of the stopped work. No released engine version or installed Chat capability is implied by the declaration.


Continuation confirmation follows the mutable engine history across all its ledger aliases. Before a confirmed continuation starts, a durable compare-and-set reserves that history and marks its latest confirmation pending. A failed or unconfirmed save prevents every older alias from selecting stale tool history; selecting an older ledger row cannot bypass the latest state. Confirmed v1 histories keep receipt-bearing settlement even on an ordinary unbudgeted resume. Explicit budgeted continuity requires confirmed backing once v1 has observed a history. A history v1 has never observed, such as one created before the extension, holds no budgeted work: an unbudgeted resume retains its previous adapter path, and a budgeted resume starts observing it, pending like a fresh history, records `engine_continuation_observed` on its ledger row, and resumes the engine's own save.

A run that reserves an engine history holds an OS lock keyed by that history for as long as its process lives; the OS releases it however the process ends, including a hard kill. A start that finds the reservation's lock held refuses with *"Another run of this engine history is still running"*. A start that finds a pending reservation nobody holds, and no receipt retained by the run that made it, recovers it: that run was stopped, killed or crashed before its result. The engine saves its history atomically, once per finished query, so the history it last saved is a whole transcript, from before the stopped run or including it. The new run continues from it, records `engine_continuation_recovered` on its ledger row, and marks a still-`running` owner row `orphaned`. When no run of the history ever retained a receipt and v1 did not first observe it as an existing history, the engine never confirmed saving any of it, so the new run starts the engine conversation again under the same id (its session-id flag) instead of resuming. A retained receipt that did not confirm the save still refuses every alias.

The negotiated executable is canonicalized and bound to the launch, so a managed engine selector changing after the probe cannot substitute an unchecked binary. An already parsed one-shot receipt and its engine identity survive stdout delivery failure. A stream-input disconnect retains observed identity and evidence but cannot promise safe resumption when later queries may have begun without being observed.

Stream-input continuation is confirmed only when every work-bearing user query has its own budget result and the engine settles at EOF. Bounded JSONL accounting runs before forwarding and spans read boundaries. Recognized control frames and empty user input do not require query receipts; assistant prefill is covered by the next saved query. Trailing unsaved prefill, partial input and unclassified frames conservatively deny confirmation. The engine does not emit user-start frames, so output echoes cannot establish query boundaries. A later query that exits without its result cannot reuse an earlier saved receipt, even after a zero exit. Fresh explicitly budgeted histories are fenced before initialization is published, including against unbudgeted legacy resume attempts.
