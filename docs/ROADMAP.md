---
title: "OpenCoven public roadmap"
summary: "The OpenCoven public roadmap for CastCodes as the primary Coven proof surface, with Coven runtime, migration, and harness slices."
read_when:
  - Checking public project direction
  - Separating shipped work from planned work
description: "The OpenCoven public roadmap for CastCodes as the primary public workspace powered by Coven, with shipped, now, next, and later slices."
---

# OpenCoven public roadmap

**Status: Active public roadmap** — _last updated 2026-12-13 (Coven shipped and active work). Product snapshot: 2026-05-26. Threads checkpoint: 2026-10-01._

The [open-work ledger](plans/open-work.md) maps every open plan and epic to
its open issues, what is already on `main`, the next unblocked step, and who
decides. Use it, not this page, for issue-level status.

Native Automations readiness was reviewed separately on 2026-09-14. Its
[source readiness map](roadmaps/coven-automations-readiness.md) supersedes this
older product snapshot for automation status and release gates.

Protected-authority validation is tracked in
[OpenCoven/coven-threads](https://github.com/OpenCoven/coven-threads), which
the daemon imports as `coven-threads-core`. As of 2026-10-01, Threads phases
0–4 are frozen and Phase 5 (approval semantics) is active. At that checkpoint, the recorded engineering
blockers were closed, and Coven `v0.4.4` carried the integration. The human coherence acceptance and the scoped freeze remain
outstanding. The coven-threads
[delivery ledger](https://github.com/OpenCoven/coven-threads/blob/main/docs/phases.md)
is authoritative for that status. The companion
ledger reconciliation in OpenCoven/coven-threads#80
is still proposed; this dated checkpoint does not imply it has landed.

This roadmap is the public progress ledger for **OpenCoven**, **CastCodes**, and **Coven**.

It is intentionally written as a community-facing map, not an internal promise sheet. Items move when they are designed, implemented, tested, released, or deliberately cut. Dates are avoided unless a release is already scheduled.

## North star

OpenCoven is building a local-first agent workspace where autonomous coding harnesses can work inside explicit project rooms:

- **CastCodes** is the product users open: the local-first AI coding workspace and primary public proof surface.
- **Coven** is the runtime substrate: project-scoped harness sessions, PTYs, logs, artifacts, handoffs, policy, and local APIs.
- **OpenCoven** is the umbrella and lab behind the direction.

comux proved the terminal cockpit model. Its durable primitives are being folded into CastCodes so Coven has one primary product surface.

The simple promise:

> One project. Any harness. Visible work.

## How to read this roadmap

- **Shipped** means the work exists in public code or public package/release artifacts.
- **Now** means active stabilization or near-term implementation.
- **Next** means planned after the current stabilization slice.
- **Later** means directionally important, but not allowed to distract from the local-first MVP.
- **Lab** means experimental work we are exploring in public when possible, but not treating as a stable promise yet.

## Current snapshot

### CastCodes

**Status:** staged public workspace and primary Coven proof surface.

Shipped:

- Public `OpenCoven/cast-codes` repo.
- Public app identity: `CastCodes`, `cast-codes`, `dev.castcodes.CastCodes`, and `castcodes://`.
- Local-first public build boundary: no sign-in, hosted telemetry, hosted crash reporting, billing, shared sessions, upstream release feeds, or upstream feedback flows by default.
- Terminal and code workspace substrate.
- Cast Agent / Coven integration direction documented in the repo.
- Rebrand and attribution guards for public-surface changes.

Now:

- Make CastCodes the first-contact public story for Coven.
- Treat Cast Agent and Coven integration as the core direction, not a side feature.
- Define the parity milestones for absorbing the useful terminal-cockpit primitives comux proved.

Next:

- Launch isolated agent lanes from repository context.
- Choose harnesses through a CastCodes picker backed by Coven/Cast Agent.
- Create or attach a worktree/branch per lane.
- Show live terminal/output and structured Coven session status.
- Preserve and render logs/artifacts safely.
- Show changed files and inline diffs.
- Run verification gates and display results.
- Keep PR, merge, archive, and cleanup actions behind explicit approval.

Later:

- Command-palette rituals/templates: Start Coding, Review Stack, Release Check, Fix OpenClaw, Coven Dogfood Quest, and Multi-Harness Review.
- Handoff packets between harnesses.
- End-of-task retrospectives that capture what worked, what was missing, and what should become a CastCodes/Coven issue.

### Coven

**Status:** early public runtime MVP, usable by adventurous local-first developers and positioned as the runtime that powers CastCodes.

Shipped:

- Public `OpenCoven/coven` repo.
- Rust CLI command named `coven`.
- Managed `coven-code` UI for bare `coven`, `coven chat`, and `coven tui`; the prompt-first in-process TUI remains a deprecated `COVEN_LEGACY_TUI=1` compatibility fallback.
- `coven doctor` setup checks.
- Local daemon lifecycle: `coven daemon start/status/restart/stop`.
- Project-root and cwd boundary guard.
- Built-in Codex, Claude Code, and GitHub Copilot CLI harness adapters.
- Provider-owned `coven setup` login for those three harnesses, with optional
  explicitly consented ephemeral verification and redacted certification
  reports.
- Trusted opt-in recipes for Hermes 1.0.3 and OpenCode 0.1.1; experimental opt-in recipes for Grok Build 1.0.0 and Antigravity CLI 0.1.0.
- PTY-backed `coven run codex|claude|copilot <prompt>` sessions.
- SQLite-backed session metadata and event log.
- Session browser and rituals: **Rejoin**, **View Log**, **Summon**, **Archive**, **Sacrifice**.
- Scriptable and human session output: `coven sessions`, `--plain`, and `--all`.
- Same-user local IPC API for CastCodes and advanced local clients: `$COVEN_HOME/coven.sock` on Unix-like platforms and an owner-only per-profile named pipe on Windows.
- Versioned `coven.daemon.v1` API contract with named apiVersion, machine-readable capabilities, structured errors, and monotonic event cursors. See [`docs/API-CONTRACT.md`](API-CONTRACT.md).
- Compatibility tests for the external OpenClaw bridge against versioned daemon responses.
- First-run recovery hints for missing Codex, Claude Code, or GitHub Copilot CLIs.
- Real CLI smoke coverage for daemon restart, attach replay, kill, archive, summon, and sacrifice flows.
- Install verification and release wiring for macOS, Linux x64, and Windows x64 npm package paths.
- Published npm wrapper packages:
  - `@opencoven/cli`
  - `@opencoven/cli-macos`
  - `@opencoven/cli-macos-x64`
  - `@opencoven/cli-linux-x64`
  - `@opencoven/cli-windows`
- External OpenClaw bridge package kept outside OpenClaw core as an advanced compatibility path.
- Architecture, operational model, product spec, brand docs, and MVP plan.
- Cast launcher Phase 1 with verification (#99), released in v0.0.13.

Shipped in the v0.4.5–v0.5.0 releases (v0.5.0 published 2026-11-10):

- Claude Code scoped writes with a separate policy, enforced by the OS sandbox (#1651, #1670).
- Trusted-device recovery and assurance: an optional passkey recovery factor, owner-root access recovery and rotation, N-of-M threshold introductions, and optional device and Apple App Attest attestation as assurance attributes (#1556, #1552, #1639, #1549, #1558, #1650).
- Accepted v2 rendezvous routing for mobile reconnection, with connection observations kept separate from authority (#1677, #1694).
- Automations: scoped-read launch admission and preparation, scoped reads served to the harness over a private MCP channel, and a trusted Runtime Authority adapter with launch-time scope enforcement (#1471, #1460, #1604).
- Durable Ward evidence and Threads decision reservations before acknowledgment (#1622, #1643).
- Bounded durable invocation admission for agents (#1666).
- A repository cloud-maintainer skill with a checkpoint validator, and a read-only publication preflight with a blocked handoff (#1573, #1575).
- Coven Code pinned through a verified engine lock (#1713).

Shipped in v0.5.1 and v0.5.2 (published 2026-11-28 and 2026-11-29):

- One permission policy for headless Claude Code launches (#1742).
- Pinned identity preserved across mobile transport migration, and relay messages queued before a disconnect delivered ahead of its close (#1718, #1787).
- Chat workspace policy verified before a turn streams (#1721).
- Finite run budgets with saved continuation (#1797).
- Automation routine postconditions, so an exit of 0 without the expected output is not success (#1820).
- Castle folder sync owned by the daemon profile, with recoverable offline deletions and named Castles in the Host CLI (#1809, #1815, #1830).
- Atomic Ward direct-evidence persistence (#1652).
- Coven Code engine pin 0.9.3 (#1816).
- In v0.5.2: a stopped run's engine history can continue (#1859), the relay manager never cancels a pairing worker past the host proof (#1840), the optional duplicate-daemon scan is bounded under the lifecycle lock (#1851), and stored RFC 3339 timestamps are written through one facade (#1841).

Shipped in v0.5.3 (published 2026-12-11):

- Experimental opt-in recipe for Google's Antigravity CLI (`agy`) and `coven adapter models` discovery (#1946, #1986).
- Owner-only grants file extending the Claude scoped-write sandbox (#1853).
- Threads `0.3.0` integration with owner-only outcome-unknown close (#1951).
- Budgeted resume over pre-v1 engine histories (#1938) and Coven Code updater selection aligned with the active CLI engine (#1703).
- Preserved document scores in archival search (#1898), scoped maintenance evidence for worktree retirement (#1948), and extended Psyche attempt binding, exact cancellation, verifier failure settlement, and role catalog v1 (#1881, #1884, #1885, #1889, #1891, #1893, #1923, #1981).
- Security dependency updates to `serde_json` 1.0.157 and `jsonschema` 0.65.0 (#1965).

On `main` since v0.5.3, not yet in a release:

- Opt-in native Rust TUI (`coven tui --native` / `COVEN_NATIVE_TUI=1`), daemon-attributed native chat and scoped review (`crates/coven-workspace`), and scoped synthetic Messages reader (`crates/coven-messages-reader`) (#2000, #2021, #2054).
- Verifiable familiar reply attribution and continuation (`coven.reply_attribution.v1`, #1963, #1978).
- Automations operator commands: `coven automations events`, `schedule --dry-run`, `reconcile --dry-run`, and `cancel` (#1922, #1983, #1984, #2065).
- Psyche O4 adoption resolution over owner IPC (#2060, #2072), role catalog v2 (#1999), authenticated owner stop after worker entry (#2049), retained checker evidence (#2073), and Doctor familiar-order validation (#2022).
- Castle root workspace-overlap refusal on Unix (#1929) and short-lived child descriptor hygiene (#1936).
- Sequential relay connect budgets across resolved addresses (#2057) and Threads human-approval / no-veto restart tests (#2037, #2066).

Now:

- **Native Automations v1:** durable local scheduling and all four operator diagnostic/control commands are on `main`; trusted
  production authority, launched-run receipts, and full certification remain
  gated. See the [source readiness map](roadmaps/coven-automations-readiness.md)
  for executable audit evidence and dependency-ordered work under #854.
- **Native Coven TUI and workspace** (#1994, #2012): opt-in native Rust TUI and
  scoped review workspace are on `main`; building out the familiar workspace
  ahead of retiring the Coven Code engine (#1997).
- **Verifiable familiar reply attribution** (#1962): `coven.reply_attribution.v1`
  is on `main`; desktop and mobile client qualification (#1972) and read/input
  access-check decisions (#1973) remain open.
- **Trusted-device reconnection and recovery** (#787, #788): private LAN
  discovery with relay fallback (#1529), multi-Coven unlinkability (#1530), and
  push-assisted approval (#1531) are the open steps.
- **Castle folder sync** (#1901, #2003): Unix workspace-overlap refusal landed
  (#1929); Windows folder-identity comparison (#2003) and identity-file sync
  refusal (#1901) remain open.
- **Psyche** (#1238): a Coven-native Rust agent with Telegram support. O4
  adoption resolution landed (#2060); the Coven side still owes the full
  real-daemon authority conformance packet in #1230.
- **Autonomous issue-to-PR delivery** (#1442, #1444): the maintainer skill
  and publication preflight are on `main`; managed-environment pilots wait
  on a Codex Cloud environment.
- Keep the versioned daemon API contract and CastCodes integration work aligned. See [`docs/API-CONTRACT.md`](API-CONTRACT.md).
- Keep the public docs aligned with the actual CLI/API surface.

Next:

- Work the next unblocked step of each plan in the
  [open-work ledger](plans/open-work.md), which replaces the earlier goal of
  turning the MVP checklist into issues.
- **Delivery preflight:** the [allocator-aware handoff](https://github.com/OpenCoven/coven/pull/1819) is on `main`. Live managed Cloud publication and blocked-handoff acceptance stay on [#1452](https://github.com/OpenCoven/coven/issues/1452).
- **Runtime reliability:** short-lived child descriptor hygiene landed ([#1936](https://github.com/OpenCoven/coven/pull/1936)); the setup-probe cleanup follow-up remains under [#1844](https://github.com/OpenCoven/coven/issues/1844), and macOS piped-lifecycle row 11 verification continues under [#1067](https://github.com/OpenCoven/coven/issues/1067).
- **Dependencies:** continue the owner-approved move from `chrono` to `jiff` across stacked slices ([#1798](https://github.com/OpenCoven/coven/issues/1798)).
- **Claude scope admission:** the [denied-hardlink repair](https://github.com/OpenCoven/coven/pull/1813) has landed in source. The original installed Cave and Claude journey still needs separately authorized qualification under [#1792](https://github.com/OpenCoven/coven/issues/1792).

Later:

- Generic command adapter after enough real usage.
- Additional harness adapters such as Aider, Gemini, Cline, or user-defined local harnesses.
- Policy/approval hooks for sensitive actions.
- Richer session artifacts and attachments.
- **Multi-harness orchestration** (Phase 1-4, no committed timeline):
  - Phase 1: Handoff protocol and context transfer between harnesses
  - Phase 2: Capability discovery and intelligent task routing
  - Phase 3: Multi-instance coordination across harnesses
  - Phase 4: Audit dashboard and compliance tooling
- Optional cloud/team collaboration only after the local runtime is boringly reliable.

### comux migration reference

**Status:** reference/prototype evidence. comux remains useful as a standalone terminal cockpit, but it is no longer the future-facing public product surface for Coven.

What it proved:

- Public `comux` npm package and CLI command.
- tmux cockpit for visible parallel work.
- Git worktree isolation per agent lane.
- Agent launcher registry with multiple coding CLIs.
- Multi-select agent launches.
- Pane menu for inspect, merge, PR, attach, and cleanup flows.
- File browser, code preview, and diff-oriented review affordances.
- Project sidebar, pane visibility controls, and reopen flows.
- Rituals for repeatable project setups.
- Lifecycle hook docs and generated hook reference.
- Docs site and public README/spec/smoke docs.
- Coven session visibility and launch integration through the local bridge path.
- OpenClaw repair ritual direction started publicly.

Now:

- Preserve comux as legacy/reference context.
- Fold the useful primitives into CastCodes-native concepts.
- Avoid positioning comux as a second flagship cockpit in beginner/product docs.

Next:

- Use the CastCodes + Coven demo loop:
  1. Open a project in CastCodes.
  2. Launch a Coven-backed Codex or Claude Code lane.
  3. Watch live terminal output and structured session status.
  4. Inspect files, diffs, logs, and artifacts.
  5. Verify, merge, PR, archive, or clean up explicitly.
- Add public issues for rough edges discovered during dogfooding.
- Improve onboarding for CastCodes, agent CLI detection, and Coven availability.
- Make Discord updates easy to generate from shipped commits and roadmap issues.

Lab:

- Desktop shortcuts and faster project/session switching.
- Chat/intake handoff into CastCodes/Coven sessions.

### Advanced integration paths

**Status:** compatibility and advanced architecture, not the beginner public story.

Shipped:

- Technical OpenClaw bridge spike completed and intentionally parked before merging into core.
- External external OpenClaw bridge plugin direction established so OpenClaw core stays clean.
- Local socket/API boundary makes Coven the authority layer.

Now:

- Treat the Coven API as the compatibility boundary.
- Add compatibility tests before encouraging broad plugin usage.
- Keep intake/OpenClaw copy honest: advanced intake and orchestration sit above Coven; they do not replace CastCodes as the public workspace or Coven as the runtime substrate.

Next:

- Publicly document the supported plugin path once API versioning lands.
- Keep advanced demos secondary to the CastCodes + Coven product demo.

## Milestone map

```mermaid
flowchart LR
  A["A. Local runtime foundation\n(mostly shipped)"] --> B["B. CastCodes workspace foundation\n(now)"]
  A --> C["C. Transparent community loop\n(now)"]
  B --> D["D. Harness expansion\n(next/later)"]
  C --> D
  B --> E["E. Visible lane → verify → review\n(next/lab)"]
  A --> E
  D --> F["F. Multi-harness orchestration\n(planned, phased)"]
  E --> F

  style A fill:#9A8ECD,stroke:#D4B5FF,color:#1A1825
  style B fill:#9A8ECD,stroke:#D4B5FF,color:#1A1825
  style C fill:#C5BDED,stroke:#D4B5FF,color:#1A1825
  style D fill:#3D3547,stroke:#9A8ECD,color:#fff
  style E fill:#3D3547,stroke:#9A8ECD,color:#fff
  style F fill:#3D3547,stroke:#9A8ECD,color:#fff
```

Colour coding mirrors maturity: filled lavender is shipped or stabilising; outlined slate is next/later. Edges show prerequisite direction, not a strict schedule.


## Public milestones

### Milestone A — Local runtime foundation

Status: **mostly shipped**

- [x] Public repo and docs
- [x] `coven` CLI
- [x] Project-root safety
- [x] Codex and Claude adapters
- [x] PTY sessions
- [x] SQLite session/event ledger
- [x] Daemon lifecycle
- [x] Local sessions/events API
- [x] Versioned API contract
- [x] Compatibility tests for external clients

### Milestone B — CastCodes workspace foundation

Status: **now / migration target**

- [x] Public CastCodes repo and app identity
- [x] Local terminal and code workspace substrate
- [x] Cast Agent / Coven integration direction documented
- [ ] CastCodes direction doc linked from public surfaces
- [ ] isolated agent lane from repo context
- [ ] Coven-backed harness picker
- [ ] worktree/branch isolation per lane
- [ ] changed-file and inline diff review surface for lanes
- [ ] verification result display
- [ ] explicit PR/merge/archive/cleanup workflow
- [ ] documented end-to-end CastCodes + Coven demo

### Milestone C — Transparent community loop

Status: **now**

- [x] Public roadmap document
- [ ] GitHub milestone labels for `roadmap`, `now`, `next`, `later`, `area:coven`, `area:comux`, `good first issue`, `help wanted`
- [ ] First public Discord roadmap post
- [ ] Weekly shipped/building/next update cadence
- [ ] Public issue board linked from Discord

### Milestone D — Harness expansion

Status: **next/later**

- [x] Future harness research started
- [x] Adapter contract documented
- [ ] Generic command adapter design from real usage
- [ ] Third harness proof
- [ ] Harness compatibility docs

### Milestone E — Visible lane to verification to review

Status: **next/lab**

- [ ] CastCodes creates or attaches a Coven-backed lane
- [ ] Coven owns the session and event log
- [ ] CastCodes shows the session for review
- [ ] verification gates run and display results
- [ ] user explicitly merges, PRs, archives, or deletes work

### Milestone F — Multi-harness orchestration (Phase 1-4)

Status: **planned, no committed start date**

**Phase 1: Handoff Protocol (Weeks 1-2)**
- [ ] Handoff API design and TypeScript implementation
- [ ] Context transfer format and validation
- [ ] Harness-to-harness explicit handoff (e.g., OpenClaw → Claude Code)
- [ ] Handoff ledger (PostgreSQL)
- [ ] End-to-end test: Cody hands off test failure to Claude for file editing

**Phase 2: Capability Discovery & Router (Weeks 3-4)**
- [ ] Harness capability registry and declaration
- [ ] Task router: auto-select best-fit harness
- [ ] Load balancing and fallback chains
- [ ] SLA enforcement and timeout handling
- [ ] Test: "Fix this bug" routes to best-fit harness automatically

**Phase 3: Multi-Instance Coordination (Weeks 5-6)**
- [ ] Distributed context store (Redis + PostgreSQL)
- [ ] Harness registration and health heartbeat
- [ ] Task affinity routing (resource constraints)
- [ ] Scale to multiple Coven instances per user
- [ ] Test: Local + remote harnesses coordinate without collision

**Phase 4: Audit & Observability (Weeks 7-8)**
- [ ] Audit dashboard: task timeline and handoff trace
- [ ] Compliance export (redacted traces)
- [ ] Prometheus metrics and alerting
- [ ] Full visibility into orchestrated work
- [ ] Test: Legal/compliance can query full history

## Discord transparency model

We should keep Discord updates lightweight and repeatable.

### Suggested channels

- `#roadmap` or a forum-style `Roadmap` channel for milestone threads.
- `#dev-updates` for weekly summaries.
- `#help-wanted` for scoped issues that community members can actually pick up.

### Weekly update template

```md
## OpenCoven weekly update — YYYY-MM-DD

### Shipped
- ...

### Building now
- ...

### Next up
- ...

### Help wanted
- ...

### Links
- Roadmap: https://github.com/OpenCoven/coven/blob/main/docs/ROADMAP.md
- Coven issues: https://github.com/OpenCoven/coven/issues
- CastCodes issues: https://github.com/OpenCoven/cast-codes/issues
```

### Rules for honest updates

- Do not promise dates unless we are already in release mode.
- Link shipped work to commits, releases, issues, or docs.
- Mark experiments as **Lab** instead of pretending they are committed roadmap items.
- Lead beginner/product updates with **CastCodes as the workspace** and **Coven as the runtime**.
- Mention comux or OpenClaw only when the update is explicitly about migration, legacy/reference context, or advanced compatibility.
- Prefer small public issues over giant vague tasks.
- Ask for help only when the task has a clear acceptance condition.

## First public Discord post

```md
We updated the public roadmap around the CastCodes + Coven story so progress is easier to follow.

The short version:
- CastCodes is the local-first AI coding workspace and primary public proof surface.
- Coven is the runtime substrate: project-scoped Codex/Claude sessions, PTYs, logs, daemon API.
- comux proved useful terminal-cockpit primitives that are being folded into CastCodes-native workflows.
- The next serious focus is hardening the Coven API contract and polishing the CastCodes + Coven demo loop.

Roadmap: https://github.com/OpenCoven/coven/blob/main/docs/ROADMAP.md
Coven: https://github.com/OpenCoven/coven
CastCodes: https://github.com/OpenCoven/cast-codes

We’ll start posting lightweight shipped / building / next updates here so the work is easier to follow and easier to help with.
```
