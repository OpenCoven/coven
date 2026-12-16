---
summary: "Runtime topology, session lifecycle, and authority boundary diagrams for Coven."
read_when:
  - Understanding how CastCodes, Coven, and advanced clients fit together
  - Auditing trust boundaries before adding a new client
title: "Architecture"
description: "Conceptual map of Coven: CastCodes as the primary workspace, the Rust daemon as authority, the CLI/TUI, advanced clients, and the versioned local IPC API contract that joins them."
---

Coven is a local-first harness substrate. CastCodes is the primary workspace and proof surface; the Rust CLI/daemon is the authority layer. The CLI/TUI, comux, and the optional OpenClaw plugin are operator, legacy, or advanced integration layers.

The versioned local IPC API contract lives in [API contract](../reference/api-contract.md). The daemon uses a filesystem-permission-protected Unix socket on Unix-like hosts or an owner-only named pipe on Windows, and does not bind TCP by default. Clients should handshake with [`GET /api/v1/health`](../daemon/health.md) and negotiate against `apiVersion: "coven.daemon.v1"` plus the `capabilities` object before depending on session or event response shapes. All error responses use the structured `{ error: { code, message, details } }` envelope documented in [Error envelope](../daemon/error-envelope.md).

## Runtime topology

```mermaid
flowchart LR
  User[Developer] --> CastCodes[CastCodes workspace]
  CastCodes -->|HTTP over same-user local IPC| Daemon[Coven daemon]

  User --> CLI[coven CLI / TUI]
  CLI -->|direct commands| Rust[Coven Rust CLI]
  Rust --> Daemon

  Comux[comux legacy/reference] -.->|HTTP over same-user local IPC| Daemon
  OpenClaw[OpenClaw] --> Plugin[external OpenClaw bridge plugin]
  Plugin -.->|HTTP over same-user local IPC| Daemon

  Daemon --> Control[Control plane: capability discovery + action routing]
  Control --> Policy[Policy + permission hints]
  Control --> AdapterBus[Adapter/event bus]
  AdapterBus -. desktop automation .-> DesktopUse[desktop-use adapters]

  Daemon --> Boundary[Project-root + cwd guard]
  Boundary --> Adapter[Harness adapter router]
  Adapter --> Bundled[Bundled compatibility defaults: Codex / Claude Code / GitHub Copilot CLI]
  Adapter -. opt-in recipe .-> Trusted[Trusted recipes: Hermes 1.0.3 / OpenCode 0.1.1]
  Adapter -. experimental recipe .-> Experimental[Experimental recipes: Grok Build 1.0.0 / Antigravity CLI 0.1.0]
  Adapter -. future direction .-> Future[Aider / Gemini / Cline / custom]

  Daemon --> Store[(SQLite session ledger)]
  Daemon --> Events[(append-only event log)]
  Bundled --> Events
  Trusted --> Events
  Experimental --> Events
```

## Session lifecycle

```mermaid
sequenceDiagram
  participant U as User
  participant C as coven CLI/TUI
  participant D as Rust daemon
  participant S as SQLite store
  participant H as Harness PTY

  U->>C: coven run codex "fix tests"
  C->>D: POST /api/v1/sessions(projectRoot, cwd, harness, prompt)
  D->>D: canonicalize projectRoot + cwd
  D->>D: reject outside-root or unsupported harness
  D->>S: create session metadata
  D->>H: spawn validated argv in PTY
  H-->>S: output / exit events
  D-->>C: session id + running status

  U->>C: coven sessions
  C->>S: list active sessions, or all with --all
  C-->>U: interactive session browser

  U->>C: Rejoin / View Log / Summon / Archive / Sacrifice
  C->>D: attach/input/kill when live
  C->>S: archive/summon/sacrifice non-live session rituals
```

## Authority boundary

```mermaid
flowchart TD
  Client[CastCodes, CLI, TUI, advanced clients] --> Request[Launch / input / kill / list request]
  Request --> Rust[Rank 0 authority: Rust daemon]
  Rust --> RootCheck{projectRoot explicit?}
  RootCheck -- no --> RejectRoot[Reject]
  RootCheck -- yes --> CwdCheck{cwd canonicalized inside root?}
  CwdCheck -- no --> RejectCwd[Reject]
  CwdCheck -- yes --> HarnessCheck{harness allowlisted?}
  HarnessCheck -- no --> RejectHarness[Reject with install hint]
  HarnessCheck -- yes --> Spawn[Spawn harness with argv APIs]
  Spawn --> Ledger[Persist session + events]
```

## Intake / automation boundary

The chat/intake client should remain a chat UI, local echo/optimistic rendering surface, intent-capture layer, and tiny fast-path host for ultra-simple local actions. It should not become the automation engine.

Coven is the canonical shared local runtime for reusable automation because it centralizes:

- daemon/process ownership;
- policy and permission decisions;
- config/profile storage;
- capability discovery;
- action routing and event emission;
- adapter ownership for Accessibility, AppleScript, keyboard/mouse, window, filesystem, clipboard, and app-specific bridges.

The intended flow is:

```text
user -> chat/intake client -> Coven -> adapters -> desktop/apps
desktop/apps -> Coven -> chat/intake client UI updates
```

`GET /api/v1/capabilities` lets the chat/intake client and other clients discover what Coven can route. `POST /api/v1/actions` gives clients a stable intent envelope without coupling them directly to brittle OS automation APIs.

## Future: multi-harness orchestration (Phase 1-4)

Coven v0 is single-harness per session. Future phases will add multi-harness orchestration:

<Columns>
  <Card title="Phase 1 — Handoff" href="/familiars/handoff" icon="git-branch">
    Explicit transfer of task + full context between harnesses. Adds `POST /api/v1/handoff`.
  </Card>
  <Card title="Phase 2 — Routing" href="/familiars/orchestration" icon="route">
    Capability discovery, router, load balancing. Adds `POST /api/v1/task/execute`.
  </Card>
  <Card title="Phase 3 — Affinity" icon="anchor">
    Multi-instance, distributed context, affinity constraints. Adds health heartbeat + node registration.
  </Card>
  <Card title="Phase 4 — Audit" icon="scroll">
    Handoff ledger queries and metrics for compliance and observability.
  </Card>
</Columns>

The Rust daemon stays the authority boundary throughout. Orchestration logic can live above the daemon, delegating safety-critical decisions (process spawning, cwd validation, capability checking) to Coven.

## Related

- [Runtime topology](runtime-topology.md)
- [Authority boundary](authority-boundary.md)
- [Control plane](control-plane.md)
- [Session lifecycle](../sessions/lifecycle.md)
- [Safety model](../daemon/safety-model.md)
