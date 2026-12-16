---
title: "Coven product spec"
summary: "The Coven product thesis, MVP scope, CastCodes proof surface, harness direction, CLI/TUI surface, daemon API, and advanced integration plan for the local agent runtime."
read_when:
  - Reviewing product scope and MVP boundaries
  - Checking whether a docs claim matches current product intent
description: "The Coven product thesis, MVP scope, CastCodes proof surface, harness direction, CLI/TUI surface, daemon API, and advanced integration plan for the local agent runtime."
---

# Coven product spec

## Product thesis

Coven is a Rust-first harness substrate for running coding agents as project-scoped, observable, attachable sessions. It lets developers bring the harnesses they already trust into a controlled local runtime instead of forcing one agent provider or UI.

CastCodes is the primary public proof surface for that runtime: the local-first AI coding workspace where users open visible lanes, inspect work, review diffs, verify changes, and decide what lands.

North star: **One project. Any harness. Visible work.**

## MVP scope

The MVP proves the core runtime loop:

- A standalone CLI binary named `coven`
- A local daemon for supervised sessions
- Explicit project-root boundaries
- Interactive PTY session execution
- Session metadata and event persistence
- Commands and TUI flows for running, browsing, rejoining, viewing, archiving, summoning, sacrificing, and killing live sessions through the daemon API
- A minimal local API for CastCodes and advanced local clients
- CastCodes-facing runtime contracts that keep the daemon authoritative while the workspace owns presentation and review UX
- An external OpenClaw plugin package as an advanced compatibility path that consumes that API without entering OpenClaw core
- Public distribution and documentation for early adopters

Out of scope for MVP: marketplace plugins, cloud sync, multi-user collaboration, a full comux rewrite, bundled OpenClaw core integration, or replacing OpenClaw.

## Built-in v0 harness direction

Coven v0 ships with bundled compatibility adapters for Codex, Claude Code, and
GitHub Copilot CLI. These adapters detect local CLI availability, construct
commands without shell interpolation where possible, run the harness inside a
validated project `cwd`, and expose output/input through Coven-managed PTY
sessions.

Terminal UX should stay centered on the lightweight `coven` command and a human session browser:

```sh
coven
coven tui
coven run codex "fix tests"
coven run claude "polish this UI"
coven run copilot "review this change"
coven sessions
coven sessions --plain
```

In an interactive terminal, `coven sessions` opens a browser with readable actions such as **Rejoin**, **View Log**, **Summon**, **Archive**, and **Sacrifice** so users do not have to memorize session ids. Plain output remains available for scripts and pipes.

## Adapter maturity and future path

Hermes 1.0.3 and OpenCode 0.1.1 are trusted opt-in recipes through the adapter
manifest/registry contract; they are not bundled defaults. Grok Build 1.0.0 and
Antigravity CLI 0.1.0 are experimental opt-in recipes. The adapter model supports future targets such
as Aider, Gemini, Cline, and custom command adapters without requiring Coven
to become a full plugin marketplace in the MVP.

## Current architecture

```mermaid
flowchart LR
  User[Developer] --> CastCodes[CastCodes workspace]
  CastCodes --> Daemon[Coven Rust daemon]
  User --> CLI[coven CLI / TUI]
  CLI --> Daemon
  Comux[comux legacy/reference] -.-> Daemon
  OpenClaw[OpenClaw] --> Plugin[external OpenClaw bridge plugin]
  Plugin -.-> Daemon
  Daemon --> Store[(SQLite session ledger)]
  Daemon --> Router[Codex / Claude / Copilot adapter router]
  Router --> PTY[Harness PTYs]
```

For fuller diagrams, see [Architecture diagrams](ARCHITECTURE.md).

## Relationship to CastCodes and advanced clients

Coven is the local runtime substrate. CastCodes is the primary workspace and public proof surface for Coven-managed lanes, session history, logs, artifacts, verification, and review.

comux proved visible terminal-cockpit primitives such as panes, worktree isolation, agent launchers, rituals, diff review, merge/PR cleanup, lifecycle hooks, and Coven session visibility. Those primitives should fold into CastCodes-native concepts instead of positioning comux as a second flagship cockpit.

OpenClaw can delegate project-scoped harness launches to Coven only through the external OpenClaw bridge plugin, not through bundled OpenClaw core code. Chat/intake surfaces may consume Coven session status, intake, or notifications where useful, but they are advanced integration paths rather than the beginner product story.

Coven should integrate with these projects without being owned by any one of them: it is the room where harnesses run, while CastCodes is the product where most users should feel that runtime.

## External OpenClaw plugin boundary

The OpenClaw integration is externalized. The OpenClaw repo should not include OpenCoven or Coven code, and Coven should not depend on OpenClaw internals.

The external OpenClaw bridge plugin is a compatibility adapter:

- OpenClaw ACP runtime calls enter the plugin.
- The plugin validates config and connects to the local Coven socket.
- The Rust daemon revalidates project roots, cwd, harness ids, input, and kill requests.
- Coven launches and supervises the harness PTY.
- The plugin maps Coven events back into OpenClaw ACP runtime events.

This makes the socket API the contract. Protocol versioning, compatibility tests, and release notes belong in the Coven repo and plugin package, not in OpenClaw core.

## Public-first status

Coven is public now while the safety model, daemon behavior, adapter contracts, and user experience continue to mature. Public packaging should stay conservative, and readiness should be judged by whether early adopters can reliably run Codex and Claude Code in visible, attachable, project-scoped sessions.

## MVP scope at a glance

```mermaid
flowchart TB
  subgraph InScope["In scope for MVP"]
    direction TB
    Cli["coven CLI / TUI"]
    Doc["coven doctor"]
    DaemonOps["Daemon lifecycle"]
    PrjGuard["Project-root + cwd guard"]
    Codex["Codex adapter"]
    Claude["Claude Code adapter"]
    Pty["PTY sessions"]
    Store["SQLite session ledger + events"]
    Rituals["Archive / Summon / Sacrifice"]
    Api["/api/v1 socket API"]
    Plugin["External OpenClaw bridge plugin"]
    Docs["Public docs and distribution"]
  end

  subgraph OutOfScope["Out of scope for MVP"]
    direction TB
    Marketplace["Marketplace plugins"]
    Cloud["Cloud sync"]
    Multi["Multi-user collaboration"]
    Rewrite["Full comux rewrite"]
    Bundled["Bundled OpenClaw core integration"]
    Replace["Replacing OpenClaw"]
  end

  InScope -. revisit after MVP .-> OutOfScope
```

The boundary above is normative for v0. Anything in **OutOfScope** is recorded on the roadmap, not built into the runtime substrate.

## Canonical community handles

Use these exact public handles/links when Coven docs or package metadata mention community channels:

- Discord: `discord.gg/opencoven`
- X / Twitter: `@OpenCvn`
