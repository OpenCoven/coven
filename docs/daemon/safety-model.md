---
summary: "Coven's local trust boundary, secret handling, socket posture, and automation approvals."
read_when:
  - Auditing Coven before adding a new client or remote bridge
  - Writing a security review for an integration
title: "Safety model"
description: "Four invariants of the Coven safety model: daemon as sole authority, same-user local IPC trust, no stored credentials, and explicit destructive rituals."
source_adjacent_reason: "States the trust boundary and the remote screen grant that crates/coven-cli enforces in its daemon, launch environment, and coven familiar screen commands."
---

Coven's safety model rests on four invariants:

1. **The Rust daemon is the only authority.** Clients can ask; only the daemon decides whether to spawn a PTY, canonicalize a path, or mutate the ledger.
2. **Local IPC is same-user local trust.** The daemon uses a filesystem-permission-protected Unix socket on Unix-like hosts or an owner-only named pipe on Windows, never TCP by default. No daemon OAuth, JWTs, bearer tokens, API keys, or browser cookies.
3. **Coven never stores provider credentials.** Each harness keeps using its own login. The one secret Coven keeps is a familiar's remote screen password, and only in the OS keychain (see [Remote screens](#remote-screens)).
4. **Destructive operations are explicit.** Sacrifice refuses live sessions and requires `--yes`. Relief verbs in `coven pc` require `--confirm`.

## Trust boundary

```mermaid
flowchart LR
  Client[Same-user client] --> IPC[/api/v1 over Local IPC/]
  IPC --> Daemon[Rust daemon]
  Daemon --> Harness[Harness PTY]
  Daemon --> Store[(SQLite)]
```

The same OS user able to connect to the local IPC endpoint has full local access. Coven relies on Unix socket filesystem permissions on Unix-like hosts and owner-only named-pipe access on Windows.

## What Coven validates

- **Project root.** Must be explicit, absolute, and canonicalize to itself.
- **Working directory.** Must canonicalize inside the project root.
- **Harness id.** Must match an allowlisted adapter.
- **Live input.** Forwarded only to running sessions you own.
- **Kill requests.** Refused if the session is not live.
- **Session ids.** Validated as ULIDs the daemon issued.

See [Authority boundary](/concepts/authority-boundary).

## Secret handling

- Coven does not read provider API keys.
- Coven records harness output as append-only session events so attach, replay, and audit workflows can work. Treat `$COVEN_HOME` as sensitive local state.
- Diagnostics bundles redact known secret-shaped tokens by default. See [Diagnostics bundle](/help/diagnostics-bundle).
- Runtime state under `$COVEN_HOME` must not be committed to source control.

## Remote access

Coven does **not** bind a TCP port by default. On Unix-like hosts, remote access requires explicitly starting the unauthenticated, loopback-only TCP listener with `coven daemon serve --tcp 127.0.0.1:3000`, then forwarding it with SSH or Tailscale; never bind it publicly. See [Remote access](/daemon/remote-access).

## Remote screens

[`coven familiar screen set`](/reference/cli-familiar-screen) lets one familiar's `computer` tool see and control a Mac on your tailnet over Screen Sharing (VNC). Off by default.

- **Naming the screen is the grant.** Coven Code runs for that familiar get the screen. That includes Chat turns and other workspace-scoped or headless runs, which cannot show a prompt, so the engine allows each `computer` action there without asking. Only grant a screen you are willing to let that familiar drive unattended. A `deny` rule for `computer` still wins, and `coven familiar screen clear` takes the grant back.
- **Interactive Coven Code sessions still prompt** before each `computer` action.
- **Tailscale is the only encryption.** VNC does not encrypt the screen or the keystrokes, so the engine connects only to Tailscale addresses, inside the WireGuard tunnel.
- **The route check is not server identity verification.** `coven familiar screen show` and `coven doctor` check that the host resolves only to `100.64.0.0/10` or `fd7a:115c:a1e0::/48`; the engine also checks that its own end of the connection is a Tailscale address. Neither proves which machine answered.
- **`100.64.0.0/10` is also carrier-grade NAT space.** An address in it passes the check even off a tailnet, for example behind an ISP's NAT. Prefer the Mac's MagicDNS name.
- **The password stays in the keychain.** It is stored under service `ai.opencoven.coven.remote-screen.<familiar>`, never in a file, the environment, argv, logs or output. Coven passes the engine only the address, the account and the service name; the engine reads the password itself.
- **Only that familiar's engine launches receive it.** Every other engine launch has the variables removed, and Runtime Authority envelope and scoped read launches never receive them, because they promise not to widen the launch environment. The variables are listed in the Environment section of the engine contract (`docs/ENGINE-CONTRACT.md` in the Coven repository).

## Automation approvals

Coven's destructive operations require explicit confirmation:

- `coven sacrifice <id> --yes` — permanent delete.
- `coven pc relief --confirm` — kill processes or clear caches.
- `coven patch openclaw` — never commits or pushes in v0.

Clients that wrap Coven (CastCodes, comux, OpenClaw plugin) must surface the same confirmations and never strip them.

## Related

- [Auth posture](/daemon/auth-posture)
- [Trust boundary](/daemon/trust-boundary)
- [Remote access](/daemon/remote-access)
- [Provider auth boundary](/harnesses/provider-auth)
