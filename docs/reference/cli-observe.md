---
summary: "Read-path observability commands: status, familiars, skills, memory, research, calls, hub, scheduler, travel, and session inspection."
read_when:
  - Checking what your coven is doing from a terminal
  - Scripting against Cave-parity read views
source_adjacent_reason: "Documents the observe command surfaces implemented in this repository, including their terminal rendering contract."
title: "coven observability commands"
description: "Reference for coven status, familiars, skills, memory, research, calls, hub, scheduler, travel, and sessions show/events/log: terminal parity with the CovenCave dashboard and the daemon API."
---

# Observability commands

Everything the CovenCave dashboard reads is also visible from the terminal.
The commands in the table below are **read-only** and each takes `--json` for
machine-readable output that carries the same body as the corresponding daemon
API route. Most read persisted `~/.coven` files and SQLite state without a
running daemon; `coven hub status` requires the daemon's live hub snapshot.
`coven memory open` is a separate local-dashboard launcher described after the
table.

| Command | Human view | `--json` body |
|---|---|---|
| `coven status` | Ecosystem overview | `{ "health": …, "overview": … }` composition of `GET /api/v1/health` and `GET /api/v1/overview` |
| `coven familiars [<id>]` | Roster table, or one familiar's Ward surface (tiers, protected paths, principal binding) | `GET /api/v1/familiars[/:id/ward]` |
| `coven skills` | Skill inventory | `GET /api/v1/skills` |
| `coven memory` | Memory file table | `GET /api/v1/memory` |
| `coven research` | Research loop log | `GET /api/v1/research` |
| `coven calls [<id>]` | Delegation ledger (list or detail) | `GET /api/v1/coven-calls[/:id]` |
| `coven calls --session <id>` / `--familiar <id>` | The call of one callee session, or the calls a familiar made or received | `GET /api/v1/coven-calls?sessionId=…&familiarId=…` |
| `coven hub status` | Hub role, nodes, queue depth (requires a running daemon) | `GET /api/v1/hub/status` |
| `coven hub nodes` | Executor node table | `GET /api/v1/hub/nodes` |
| `coven hub jobs [--state <s>]` | Job table | `GET /api/v1/hub/jobs[?state=s]` |
| `coven hub routing` | Routing decisions | `GET /api/v1/hub/routing` |
| `coven sessions show <id>` | One session's record | `GET /api/v1/sessions/:id` |
| `coven sessions events <id>` | Recorded events (redacted) | `GET /api/v1/sessions/:id/events` |
| `coven sessions log <id>` | Log lines | `GET /api/v1/sessions/:id/log` |

`coven familiar create` is the one write command under `coven familiars`. It
adds a familiar to the roster; see
[`cli-familiar-create.md`](cli-familiar-create.md).

## Automations inspection

These commands require a compatible running daemon on owner-local IPC:

```sh
coven automations status --json
coven automations occurrence <occurrence-id> --json
coven automations run <run-id> --json
coven automations attempts <run-id> --json
coven automations explain <automation-id> --json
coven automations reconcile <run-id> --dry-run --json
```

They issue existing read control actions through the identity-bound Rust daemon
client. They do not start the daemon, initialize local state, repair records,
or dispatch work. If the daemon is unavailable, check `coven daemon status`.
A missing occurrence, run or routine exits unsuccessfully; it is not an empty
healthy result. A tombstoned routine also exits unsuccessfully, and says so.

Output uses `schemaVersion: "coven.automations.inspection.v1"` and a
`scheduler`, `occurrence`, `run`, `runId`/`attempts`, or `explanation` field. Both display modes
use the same privacy-minimized projection; omitting `--json` adds a heading.
Raw logs, adoption keys and free-form failure reasons are omitted. Structured
states, fences, retry classifications and nullable settlement times remain
visible. An occurrence's `runsTruncated` marker must be respected: the returned
run list is bounded and does not prove complete history.

Scheduler status reports persisted authority, last-pass and queue observations.
An assigned authority or a previous successful pass is not a current liveness
or overall health guarantee.

`explain` lists every condition that keeps planning from scheduling the routine,
in this order: `not_active`, `quarantined`, `definition_unavailable`,
`schedule_history_unreadable`. The third also covers stored revision metadata
that planning cannot verify.
Each carries a `nextStep`. Only when none holds does it report `next_slot`, the
schedule's first slot after `observedAt`. That is not a promise of a launch:
the scheduler's liveness is outside it (see `coven automations doctor`).
Beside the conditions, `work` lists the routine's claimed, running and
recovery-required occurrences, its other running runs, and what a scheduler
pass would claim from as the store stands: an eligible occurrence, or a due
slot it has yet to plan, after misfire policy skips the older of the two. It says
whether each holds claims, which keeps every other occurrence of the routine
from being claimed. Follow one with
`coven automations occurrence <id>`, `coven automations run <id>` or
`coven automations leases --automation-id <id>`.
Each `work` item carries a `code`, whether it holds claims, and a `nextStep`.
The codes, and what the next daemon pass does with each:

| `code` | What it is | `nextStep` |
| --- | --- | --- |
| `in_flight` | a claimed or running occurrence the pass leaves alone, or acts on only in the cases the contract lists under each code below | `inspect_occurrence` |
| `claim_stale` | a daemon claim from another scheduler generation with no run; the next pass returns it to `planned` | `await_scheduler_pass` |
| `lease_expired` | a claim whose lease has expired with no running run, with `leaseExpiresAt`; the next pass settles it `failed` | `await_settlement` |
| `running_run` | a running run whose occurrence is not one of the routine's live ones: settled, another routine's, missing, or planned without being a retry on it; the contract says what the pass does with it | `inspect_run` |
| `retry_waiting` | a retry on a planned occurrence waiting for `notBefore`, with `deadlineAt` | `await_retry` |
| `retry_expired` | a retry past its deadline, with `deadlineAt`; the next pass settles it `failed` | `await_settlement` |
| `retry_held` | a failed attempt held for an operator retry until the run's deadline, with `deadlineAt`; `coven automations retry` opens one first | `await_settlement` |
| `session_finished` | a run whose session has finished; the next pass settles it, holds a plain failure for an operator retry, or holds a Runtime Authority run for recovery | `await_settlement`, or `await_runtime_authority` |
| `timeout_expired` | a run whose session is still running past the run's deadline, with `deadlineAt`; the next pass stops it, then settles it `failed` or holds it for recovery | `await_settlement`, or `await_runtime_authority` |
| `launch_abandoned` | a launch whose session has not started when its claim's lease expires, with `leaseExpiresAt`; the next pass stops it, then settles or holds it | `await_settlement`, or `await_runtime_authority` |
| `cancellation_expired` | a run whose cancellation was left `requested` or `stopping` past its execution lease; the next pass finishes it, settling the run `cancelled` or holding it for recovery | `await_cancellation`, or `await_runtime_authority` |
| `stop_fenced` | a run under a stop fence that no row above names: the pass defers to the stop that holds it. The step says what ends the fence: the requested cancellation holding it, the pass that reaches the run's own expired timeout fence and settles the run by the deadline rule, or its expired recovery fence and holds the run for recovery, or nothing, including a fence whose expiry cannot be read | `await_cancellation`; `await_settlement` or `await_runtime_authority`; `inspect_run` when no pass ends it |
| `eligible_now` | a planned occurrence the next pass claims, unless misfire policy skips it | `await_scheduler_pass` |
| `due_unplanned` | the slot the next pass plans, with no `occurrenceId` | `await_scheduler_pass` |
| `recovery_required` | an occurrence held for recovery, with the step recovery itself takes | `recover_occurrence`, `cancel_run`, `await_cancellation` or `await_runtime_authority` |

The next steps, and what an operator does for each:

| `nextStep` | Do |
| --- | --- |
| `inspect_occurrence`, `inspect_run` | read `coven automations occurrence <id>` or `coven automations run <id>` and its `attempts`; the pass does not release this hold on its own |
| `await_scheduler_pass`, `await_retry`, `await_settlement`, `await_cancellation` | nothing: the next pass of the daemon holding the scheduler authority acts, about once a minute; `coven automations status` shows its last pass. A `retry_held` run can be retried first with `coven automations retry` |
| `await_runtime_authority` | nothing in the CLI: a Runtime Authority run stays held for recovery until a trusted adapter consumes its evidence (#857) |
| `recover_occurrence` | record a determination with `coven.automations.occurrence.recover.v1` |
| `cancel_run` | cancel the run's live attempt with `coven.automations.run.cancel.v1`; recovery refuses it until then |

The conditions' next steps are `activate_if_intended`, `review_failure_then_unquarantine`
and `revise_definition`, and `none` for `next_slot`. Every time an item carries
is in canonical millisecond form; a stored time the pass compares as text is
shown only when it is stored that way. The full rules, including when a run the
pass acts on stays `in_flight` or `running_run`, and which stores fail every
pass, are in the [API contract](../API-CONTRACT.md#automations-explanation).
Principal-scoped reads and the remaining operator surface are still tracked by
#858.

`reconcile <run-id> --dry-run` previews what `coven.automations.occurrence.recover.v1` would decide for one run held for recovery, and why it is held. `--dry-run` is required: without it the command is refused before any request, because no mutating form exists. Recovery itself stays the owner's determination. The `reconcile` field reports the run's status, its occurrence's state, the latest attempt and its session status, and `held`. It also lists `findings`, enumerated codes read from stored rows, such as `attempt_ambiguous`, `stop_fence_live`, `restart_reconciliation_pending`, `deadline_passed` or, for a Runtime Authority run, settlement's verdict on its evidence (`terminal_evidence_missing`, `scoped_read_withheld`, …). For `failed_deterministic` and `retry_with_new_attempt`, it says whether recovery would accept the determination now and the state it would leave, or the code it would refuse with. A held run's `externalEffect` is always `undetermined`: the store never proves what ambiguous work did outside it, and the preview never suggests a retry. An unknown run, a non-owner caller and a daemon that predates the preview each exit with a fixed message. The full contract is in the [API contract](../API-CONTRACT.md#automations-reconcile-preview).

### Event history

`coven automations events` pages through the events the daemon has committed, oldest first. It requires a running daemon over owner-local IPC.

```sh
coven automations events --json
coven automations events --after 41 --limit 50 --json
coven automations events --stream run --id <run-id> --from 2026-09-01T09:00:00Z
```

Without `--stream` it reads the feed, which contains every stream's events in the order the daemon committed them. `--stream automation`, `occurrence` or `run` reads one stream and needs `--id`. The feed takes no `--id`. `--after <cursor>` returns the events after that cursor. `--from <time>` starts at the first event recorded at or after an RFC 3339 time. The two cannot be combined. `--limit` is 1 to 1000 and defaults to 100.

With `--json` the command prints one document with `schemaVersion: "coven.automations.events.v1"`.

| Field | Meaning |
| --- | --- |
| `stream` | the `kind` and `id` that were read |
| `after` | the cursor the page starts after; `null` at the start of the stream |
| `events` | for each event: `eventId`, its own `stream`, `sequence`, `recordedAt`, `kind`, and whichever of `automationId`, `occurrenceId`, `runId` and `attemptId` it names |
| `nextAfter` | the cursor to pass as `--after` for the next page; `null` while the stream holds no events |
| `pageFull` | the page holds `--limit` events, so more may follow |

Without `--json` the same page prints as one line per event (sequence, recorded time, stream, event kind) and ends with the next cursor.

Take the cursor from `nextAfter`. An event's `sequence` is its position in its own stream, and on the feed the cursor counts feed positions instead, so the two differ there.

An event's payload, summary, producer and causation are not shown, so adoption keys and failure text stay in the daemon. The command checks each page against the request before printing it, and refuses a page for another stream or one whose cursor does not follow its events.

An unknown stream fails with a fixed message and a nonzero exit. A known stream with no matching events returns an empty page. For a cursor older than the retained events, start again with `--from` or omit `--after`.

A successful read records a resume checkpoint valid for 24 hours. It can also prune up to 100 checkpoints that expired more than seven days ago. All other tables stay unchanged.

### Schedule preview

```sh
coven automations schedule --from <rfc3339> --to <rfc3339> \
  [--automation <id>] [--observed-at <rfc3339>] [--limit N] --dry-run [--json]
```

`schedule` previews the slots planning would consider in a window of at most
15 days, for one routine or for every routine, through
`coven.automations.schedule.preview.v1`. `--dry-run` is required; no form of
the command changes the schedule. Each slot is labeled `would_plan`,
`already_planned` or `misfire_latest_only`. A routine planning skips gets one
row instead: `skipped_not_active`, `skipped_quarantined`,
`skipped_definition_unavailable` or `skipped_not_scheduled`. Slots are shown in
UTC and in the routine's timezone, so a DST transition is visible before it
happens.

`--observed-at` is when the next planning pass is assumed to run; it defaults
to now and may not be in the past. Set it later than now to see what a daemon
that stays down until then would plan: misfire-latest plans only the latest
due slot and collapses the others. The text form lists rows in slot order, so
routines that share a minute sit together; `--json` uses the same projection,
under `preview`, ordered by routine. It is a preview: overlap and admission are
decided when each slot arrives. If the daemon does not advertise the action,
the command says so and sends nothing. The full rules are in the
[API contract](../API-CONTRACT.md#automations-schedule-preview).

#### Timezone corrections when upgrading from 2025b rules

The scheduler and preview now use the same bundled 2026f timezone rules on macOS, Linux and Windows. Your saved timezone name stays the same. Check the next few slots with `coven automations schedule --dry-run` before upgrading a time-sensitive routine. A missing local hour is skipped. When an hour repeats, only its first occurrence runs.

| Routine timezone | Change to the UTC schedule |
| --- | --- |
| `America/Vancouver`, `Canada/Pacific` | From November 1, 2026, the former winter shift disappears. A 09:00 routine that day runs at 16:00 UTC instead of 17:00 UTC. |
| `America/Edmonton`, `America/Inuvik`, `America/Yellowknife`, `Canada/Mountain`, `America/Winnipeg`, `America/Rainy_River`, `Canada/Central` | From November 1, 2026, affected winter slots also move one hour earlier. |
| `America/Havana`, `Cuba` | The November 2026 clock change is removed. Affected slots move one hour earlier until the rules converge in March 2027. |
| `Africa/Casablanca`, `Africa/El_Aaiun` | From September 20, 2026, affected slots move one hour later as the offset changes to UTC. |
| `Europe/Chisinau`, `Europe/Tiraspol` | The transition hour changes. For example, 02:00 on March 31, 2024 now maps to 00:00 UTC and 03:00 is skipped. |

Existing occurrence IDs and recorded UTC times are kept. If a routine has already run under the earlier rules, check its history and preview together before resuming it around a changed slot.

### Retry or cancel a run

These two commands change state through a running owner-local daemon. [`coven automations retry`](cli-automations-retry.md) opens a new attempt for a run held after failure, before its deadline.

```sh
coven automations cancel <run-id> --expected-state running [--reason <text>] [--json]
```

To cancel, confirm `running` explicitly. The optional reason can contain up to 500 Unicode scalar values. The CLI reads the run first and directs mission runs to `coven missions cancel`. It never starts the daemon. The daemon checks for an identical request before deciding whether a new cancellation can proceed. A fresh request for a settled run is refused, even if settlement happened after the read.

If you lose the answer, check `coven automations run <run-id>` before repeating the command. Use the same reason, including whether you supplied one. Repeating the request uses the same key for that run and expected state. It can replay a completed cancellation after the run settles. Changing the reason under that key is refused.

Only a confirmed cancellation exits zero. With `--json`, the output contains `schemaVersion` (`coven.automations.cancel.v1`), `runId` and `status`. Pending and recovery results include a `nextStep` command and exit nonzero. A refusal or unknown outcome exits nonzero with a fixed diagnostic on stderr.

| Status | What to do |
| --- | --- |
| `cancelled` | The daemon confirmed cancellation. |
| `pending` | The stop is pending. Check `coven automations run <run-id>`. |
| `recovery_required` | The stop needs recovery. Inspect `coven automations reconcile <run-id> --dry-run`. |

## Color

On a color-capable terminal the human views carry the Coven brand palette:
table header rows and field labels take the brand tokens, and status words
(`running`, `failed`, `queued`, `offline`, …) take their status color. Body
text, free-text columns, and every value the daemon supplies keep the
terminal's default foreground, and the layout is identical either way.

Color is suppressed — byte-for-byte identical to the uncolored output — when
stdout is not a terminal, when `NO_COLOR` is set, or with `--color=never`.
`CLICOLOR_FORCE=1` and `--color=always` force it back on through a pipe.
`--json` output is never colored. Scripts that parse the human tables see the
same bytes they always have, because they read from a pipe.

`coven doctor` is not covered by this: its prose report stays plain text
under all color settings (see [`cli-doctor.md`](cli-doctor.md)).

## coven memory open

`coven memory open` starts or reuses the local Coven daemon, then launches the
opt-in `@opencoven/coven-memory-dashboard` companion on a validated loopback
address. The companion installs separately from the npm wrapper; when it is
not installed the command prints the install instruction and exits. It does not
require the dashboard source repository or a separate `coven daemon start`
step. It does not accept `--json`; `coven memory` and
`coven memory --json` retain the read-only list behavior above. The npm wrapper
requires Node.js 24 or newer for the dashboard only, while other wrapped Coven
commands continue to support Node.js 18 or newer.

## coven status

The "what is my coven doing" front door. Complements `coven doctor`
(is my *setup* healthy?) with runtime state. This is a Unix-like example:

```text
Coven status

  daemon     running (pid 63321, socket /path/to/coven.sock)
  version    0.1.7
  sessions   3 open
  familiars  1 active / 2 total
  skills     4 installed
  research   12 iterations (last Δ 2)
  hub        1/2 nodes available (details: coven hub status)

Next: coven sessions · coven familiars · coven run <harness> "<task>"
```

On Windows, the daemon line reports diagnostic named-pipe metadata instead of
a `.sock` path. Clients needing a connection path use `state.daemon_ipc` from
`coven config paths --json`.

- The `familiars` line counts a familiar as **active** when it has an open
  session; the roster comes from `~/.coven/familiars.toml`.
- The `research` line appears only when the research log has rows; the `hub`
  line appears only when executor nodes are registered — a fresh single-host
  install stays quiet instead of alarming.
- `coven overview` is an alias for readers coming from the API route name.

`coven status --json` prints a CLI-level composition of the two stable API
bodies (this shape is owned by the CLI, like `coven daemon status --json`):

```json
{
  "health": { "ok": true, "apiVersion": "coven.daemon.v1", "…": "…" },
  "overview": { "open_sessions": 3, "total_familiars": 2, "…": "…" }
}
```

The `health.daemon` block reflects a *live* daemon only; a stale status file
shows up as `daemon: null` here, while `coven daemon status --json` reports
the `stale` state explicitly.

## Ward surface inspection

`coven familiars <id>` reads the same `ward.toml` the daemon's
Ward-enforced write path (`POST /api/v1/familiars/:id/edits`) adjudicates —
one source of truth for what a familiar's principal has protected:

```text
Familiar sage — Ward surface

  workspace  /path/to/familiar-workspace
  principal  SHA256:principal-key
  unmatched  tier 2 (logged)

  tier              path
  0      protected  SOUL.md
  2      logged     memory/
  3      free       scratch/

  protected: SOUL.md
```

Tiers: `0` protected (Gate-1 principal signature required), `1` reviewed
(held for Gate-3 coherence), `2` logged (written with a Gate-4 audit
record), `3` free. `unmatched` is the tier assigned to paths no surface
entry matches. An unknown id fails with `familiar_not_found`; a familiar
without a `ward.toml` fails with `ward_not_configured` — the same
fail-closed shapes the write path returns.

## Session inspection without a PTY

`coven attach` replays and follows interactively. For scripts, CI, and quick
glances, the `sessions` subcommands read the same ledger non-interactively:

```bash
coven sessions show 9099                   # metadata; unique id prefixes work
coven sessions events 9099 --limit 100     # recorded events, redacted payloads
coven sessions events 9099 --after-seq 42  # resume from a cursor
coven sessions log 9099                    # replay-style log lines, then exit
```

`events --json` returns the paginated envelope
`{ "events": [...], "nextCursor": { "afterSeq": n }, "hasMore": bool }` —
the same contract as `GET /api/v1/sessions/:id/events`, so a shell loop can
page with `--after-seq` exactly like an API client. Event payloads are
redacted by default before display, matching the API.

## Hub operations without curl

`coven hub` replaces hand-rolled `curl --unix-socket` calls for the read side
of hub operations (see [HUB-OPERATIONS](../HUB-OPERATIONS.md) for the
write-side protocol, which stays machine-to-machine):

```bash
coven hub status                 # role, hubId, node availability, queue depth
coven hub nodes                  # registered executors with capabilities
coven hub nodes <id>             # one node: transport, health, capabilities
coven hub jobs --state queued    # global queue by state
coven hub jobs <id>              # one job: state, route, payload preview
coven hub dispatch <jobId>       # executor dispatch record + result envelope
coven hub routing                # job→node routing decisions
```

Every verb takes `--json`, which prints the matching `/api/v1/hub/*` response
body unchanged, so scripts and humans read the same contract.

## Scheduler and travel debugging without curl

`coven scheduler` and `coven travel` follow ids the hub views hand out —
`coven hub routing` rows carry a `DECISION` column, and redispatch responses
carry a `loopId` — so operators can chase a routing decision without
`curl --unix-socket`. The write side (decisions, redispatch, profiles, deltas)
stays machine-to-machine, like the executor protocol:

```bash
coven scheduler decision <id>       # one decision: job, target, reason, inputs
coven scheduler loop <loopId>       # loop recovery state + preserved subqueue
coven travel state --client <id>    # travel/handoff state machine view
coven travel state --client <id> --profile <profileId>   # + profile freshness
```

Each verb takes `--json` and prints the matching `/api/v1/scheduler/*` or
`/api/v1/travel/state` response body unchanged. Unknown ids fail closed with
the structured API error (`scheduler_decision_not_found`,
`scheduler_loop_not_found`, `travel_profile_not_found`).

## Empty states teach setup

Each command's empty state points at the file or flow that populates it, so a
fresh install can navigate the ecosystem without reading source:

```text
$ coven familiars
No familiars configured.
Create one with `coven familiar create <name>`, or add [[familiar]] entries to ~/.coven/familiars.toml.
```

## In the interactive surfaces

The same views are reachable without leaving the interactive surfaces: the
Cast composer and the chat UI accept `/status` (alias `/overview`),
`/familiars`, `/skills`, `/memory`, `/research`, `/calls`, and `/hub`, plus the
bare words (`status`, `familiars`, `roster`, …). Every card shows the
scriptable `coven <view>` spelling so the terminal form stays discoverable.
`status` in a composer means this ecosystem overview; setup checks stay on
`doctor`/`health`.
