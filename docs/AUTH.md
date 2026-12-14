---
title: "Authentication and local access"
summary: "Coven uses a same-user local IPC access model rather than OAuth or API keys. Learn what protects /api/v1 and what remote access requires."
read_when:
  - Checking Coven's daemon auth posture
  - Designing remote access or browser-facing transport
description: "Coven uses a same-user local IPC access model rather than OAuth or API keys. Learn what protects /api/v1 and what remote access requires."
---

# Authentication and local access

_Last updated: 2026-05-26_

> The canonical public overview is
> [Authentication](https://docs.opencoven.ai/docs/reference/auth). This file
> remains beside the code for detailed threat-model and implementation notes.

Coven does not currently have daemon-level user authentication in the OAuth, JWT, bearer-token, API-key, browser-cookie, or hosted-account sense.

The current solution is a **same-user local access model**:

- The daemon exposes HTTP only through same-user local IPC: a filesystem-permission-protected Unix socket on Unix-like hosts or an owner-only named pipe on Windows.
- The daemon does not bind TCP by default.
- Clients may validate requests for UX, but the Rust daemon is the enforcement boundary.
- Harness provider credentials stay in the harness provider's normal local auth flow.
- Coven should not read, proxy, persist, or mint Codex, Claude Code, OpenAI, Anthropic, GitHub, or OpenClaw credentials.

This is intentionally a local-first MVP posture. It is suitable for same-user local clients such as CastCodes, the Coven CLI/TUI, comux, and the external OpenClaw plugin. It is not a remote API auth scheme.

```mermaid
flowchart LR
  subgraph User["Same-user trust zone"]
    direction LR
    CastCodes[CastCodes]
    CLI[coven CLI / TUI]
    Comux[comux]
    Plugin["OpenClaw bridge\nOpenClaw plugin"]
    Other[Other same-user clients]
  end

  CastCodes -->|HTTP over same-user local IPC| IPC["Local IPC"]
  CLI -->|HTTP over same-user local IPC| IPC
  Comux -->|HTTP over same-user local IPC| IPC
  Plugin -->|"Current Unix integration: socket + trust-anchor checks"| IPC
  Other -->|HTTP over same-user local IPC| IPC

  IPC --> Daemon["Rust daemon\n(authority boundary)"]
  Daemon --> Store[("SQLite store + event log")]
  Daemon --> PTY[Harness PTYs]

  Remote((Remote network)) -.-x|"REJECTED: no TCP, no auth design"| Daemon
  Browser((Browser tab)) -.-x|"REJECTED: no origin policy"| Daemon
  OtherUser((Another OS user)) -.-x|"REJECTED: socket permissions"| Daemon
```

The boundary is OS-enforced local IPC permissions plus same-user process locality. Anything outside the dashed zone is rejected by design; introducing a remote, browser, or cross-user surface requires a separate auth design (not a tunnel of the existing endpoint).

## What protects the API today

### Same-user local IPC locality

The API is not exposed as TCP by default. On Unix-like hosts, clients connect
to the Unix socket owned by the user's Coven state directory; on Windows, they
discover the fully qualified owner-only named-pipe path as `state.daemon_ipc`
from `coven config paths --json`.

New clients should treat the platform-appropriate local IPC endpoint as the trust anchor and should connect only to the versioned API under `/api/v1/...`.

### Rust authority checks

The daemon must revalidate sensitive request fields before acting, even when a client already validated them:

- API version;
- project root;
- working directory;
- harness id;
- session id;
- live-session state;
- input requests;
- kill requests; and
- control-plane action ids.

Unknown API versions, unknown action ids, unsupported harnesses, invalid session ids, and outside-root working directories must fail closed.

### Harness-owned provider auth

Coven launches supported local harness CLIs. It does not implement provider login.

Examples:

- Codex authentication remains `codex login` or the Codex CLI's own local setup.
- Claude Code authentication remains `claude doctor` or the Claude Code CLI's own local setup.

`coven doctor` may report setup hints for these tools, but Coven does not own their credentials.

### External OpenClaw plugin guardrails

OpenClaw integration is externalized through external OpenClaw bridge plugin. OpenClaw core is not a Coven trust root.

The plugin is disabled by default and must be explicitly selected as the ACP backend. The following is its **current Unix integration contract**, not a description of the Windows daemon transport. It validates the local Unix-socket trust anchor before connecting:

- `covenHome` must be an absolute, non-symlink directory.
- `socketPath` is restricted to `<covenHome>/coven.sock`.
- The socket path must not be a symlink.
- The resolved socket must be a Unix socket.
- The socket root, socket directory, and socket must be owned by the current user.
- The socket root and directory must not be group or world accessible.
- The socket path is fingerprinted around connection to catch replacement races.

These client-side checks improve defense in depth. They do not replace Rust daemon enforcement.

## What this is not

The current auth solution is not:

- OAuth;
- OpenID Connect;
- JWT sessions;
- bearer-token auth;
- API-key auth;
- browser cookie auth;
- RBAC;
- multi-user authorization;
- a CSRF/origin policy;
- a cloud account boundary; or
- permission to expose the local IPC API on localhost TCP, a remote network, or a browser page.

If a future dashboard, mobile app, remote bridge, or browser-exposed service needs to talk to Coven,
it needs an explicit additional auth and pairing design. Do not tunnel or proxy the raw daemon endpoint
into a network service and call that authenticated. That design is drafted in
[Authenticated remote listener](design/remote-listener-auth.md) (#463); until it ships, the tunnel
patterns in [Remote access](daemon/remote-access.md) are the only supported remote paths.

## Current hardening gap

The TypeScript OpenClaw plugin client already performs strict socket trust-anchor validation.

The Rust daemon owns request enforcement and local IPC behavior. Unix socket
binding verifies the selected `COVEN_HOME` owner, rejects a symlinked home, and
hardens its mode to `0700`. It binds a temporary socket inside that private
directory, sets mode `0600`, then publishes `coven.sock` with a no-clobber hard
link. Readiness probes never need to accept a publicly accessible socket while
permissions are being installed. A raced destination is preserved and startup
fails closed.

These bind-path checks are not a claim that every daemon-state operation has
been audited. Client validation remains defense in depth. Every creation,
binding, and cleanup path must preserve the following fail-closed conditions:

- `COVEN_HOME` is not owned by the current user;
- `COVEN_HOME` is group or world accessible;
- `COVEN_HOME` resolves through a symlink;
- the socket path resolves outside `COVEN_HOME`;
- an existing socket path is a symlink or non-socket file; or
- socket creation or cleanup would cross the trusted state directory boundary.

## Requirements for new clients

New Coven clients must:

- use `/api/v1/...` routes;
- call `GET /api/v1/health` before assuming compatibility;
- treat the Rust daemon as the authority boundary;
- keep provider credentials in the provider or harness auth flow;
- avoid storing repository secrets, environment dumps, private URLs, or token-bearing logs;
- use the platform-appropriate same-user local IPC endpoint rather than assuming a Unix socket path;
- fail closed on unknown harness ids or unsupported API versions; and
- avoid adding any network, browser, or remote transport without a separate auth design.
