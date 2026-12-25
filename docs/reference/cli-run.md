---
summary: "Launch a harness session inside a project root."
read_when:
  - Looking up run
title: "coven run"
description: "Reference for coven run: one-shot harness execution that spawns a session, streams events, and records the result in the Coven ledger."
source_adjacent_reason: "Mirrors the `coven run` flags and per-adapter mappings implemented in main.rs and harness.rs, including the Coven Calls flags and the stream event they emit."
---

## Usage

```bash
coven run <harness> <prompt> [flags]
```

`<harness>` is a configured harness id such as `codex`, `claude`, or `copilot`.

## Common Flags

| Flag | Behavior |
|---|---|
| `--cwd <path>` | Launch from a directory inside the resolved project root. |
| `--add-dir <path>` | Grant the harness access to an additional directory beyond its cwd; repeat the flag for multiple directories. Maps to each harness's native trust flag (`--add-dir` for codex, claude, copilot, and coven-code). Harnesses with no add-dir mechanism warn and continue. |
| `--permission <full\|read-only>` | Set the harness sandbox policy. `full` is the default; `read-only` maps to the harness's native sandbox or permission-mode flag. Harnesses without a declared sandbox mechanism warn and continue. |
| `--title <text>` | Store a readable session title. |
| `--model <id>` | Forward a model override through the adapter's declared transform. `strip_provider` (the legacy default) removes the first non-empty provider segment when the remainder is non-empty and does not start with `/`; degenerate ids such as `openai//gpt` remain unchanged. `preserve` forwards the provider-qualified id unchanged. Values that are unsafe for process argv after transformation are rejected before launch. |
| `--think` | Request deeper reasoning. Adapters that declare an effort flag map this to `<flag> high`: Claude, Coven Code, Copilot, and the Antigravity CLI recipe use `--effort`. Other harnesses warn and continue. |
| `--speed <level>` | Set a latency/reasoning hint: `fast`, `balanced`, or `thorough`. Adapters that declare an effort flag (Claude, Coven Code, Copilot, and the Antigravity CLI recipe) map these to `--effort low`, `medium`, or `high`. Other harnesses warn and continue. |
| `--fast-mode` | Turn on Claude Code's [fast mode](https://code.claude.com/docs/en/fast-mode): the same model, quicker, at a higher price. On a Claude subscription it is paid from usage credits. It is separate from `--speed`, which sets how hard the model thinks, and the two can be combined. It applies to runs without a terminal; in an interactive session, type `/fast`. Coven does not check that the model supports it. With `--stream-json`, any `fast_mode_state` Claude Code reports is passed through unchanged. Other harnesses warn and continue. |
| `--detach` | Create the session record without launching the harness. |
| `--continue [id]` | Resume a specific session, or the latest non-archived session for this project and requested harness when `id` is omitted. An explicit id or conversation lookup from another harness is rejected. Continuation creates a fresh, unarchived sibling row in the same conversation group; the selected row and its terminal/archive evidence remain unchanged. |
| `--labels <a,b>` | Attach comma-separated labels to a new session. |
| `--visibility <private\|workspace\|shared>` | Set session visibility metadata. |
| `--archive` | Archive the session after the run completes. |
| `--familiar <id>` | Inject familiar identity context. |
| `--caller-familiar <id>` | Record the run in the Coven Calls ledger as a call from this familiar to `--familiar`, and close it when the run ends. With `--stream-json`, one `coven_call` event carries the call id; otherwise it is printed as `call:` beside the session. Coven records the call and does not decide who may call whom. Requires `--familiar`; cannot be combined with `--detach`. Refusals and their codes are listed in the [API contract](/API-CONTRACT#recording-a-call-from-coven-run). |
| `--parent-session <id>` | With `--caller-familiar`, record the caller's own Coven session on the call. The session must exist and must not belong to another familiar. |
| `--stream-json` | Emit Coven JSONL events on stdout. Every top-level `session_id` identifies the current Coven ledger row, including native harness frames during continuation; native conversation identity is retained separately as `harness_session_id` when supplied. Malformed native JSONL fails the run. Codex runs as `codex exec --json` over ordinary pipes and is normalized into `assistant` / `result` events; on Windows its npm `.cmd` shim receives the prompt on stdin rather than through ConPTY. Other external non-stream adapters have raw PTY output wrapped in `output` events. See `docs/STREAM-JSON.md`. |
| `--retain-final-reply` | Opt this one native `--stream-json` run into recording a redacted final text reply for attribution. Incompatible with detached runs and streamed input. See [reply retention](../STREAM-JSON.md#reply-retention). |
| `--stream-json-input` | With `--stream-json`, read JSONL user messages from stdin for Claude stream mode. |

Examples:

```bash
coven run claude "audit this branch" --think
coven run claude "make the smallest fix" --speed fast
coven run codex "fix the failing tests" --speed thorough
```
