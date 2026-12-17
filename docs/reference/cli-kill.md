---
source_adjacent_reason: "Mirrors post_session_kill in main.rs and the process and history guarantees exercised in windows_daemon_lifecycle.rs."
summary: "Kill a running session's process."
read_when:
  - Looking up kill
title: "coven kill"
description: "Reference for coven kill: stop a running session's harness process through the daemon while keeping the session record and its event log."
---

## Usage

```bash
coven kill <session-id>
```

## Platform support

The CLI asks the daemon that owns the session to stop its harness. It uses a local socket on Unix and the owner-only named pipe on Windows. The daemon marks the session `killed` and records a kill event. The session record and append-only event log are kept.

The Windows command requires a build that includes #2200. In Windows v0.5.3, use a local client that supports the owner's named pipe and `POST /api/v1/sessions/:id/kill`.

If the request ends without confirmation, check `coven daemon status` and `coven sessions` before trying again. The client does not automatically repeat the request.

## Behavior

`coven kill` only acts on running sessions. For anything else it refuses:

```text
session `<session-id>` is not running (status: completed); only running sessions can be killed
```

After a kill, the session shows up as `killed` in `coven sessions`. Archive is
always available. Sacrifice is available only if the killed session is an
eligible non-running session without adopted/reserved evidence:

```bash
coven archive <session-id>
coven sacrifice <session-id> --yes
```

A killed adopted/reserved session remains retained; kill does not release its
evidence, and O3 defines no retention/fence release.

## Stale "running" sessions

A session whose process died externally keeps `status=running` until daemon
startup recovery marks it orphaned. If `coven kill` cannot reach a live
process for the session, run:

```bash
coven daemon restart
```

then check `coven sessions` again.

## Related

- [Session lifecycle](/SESSION-LIFECYCLE)
- [Sessions](/reference/cli-sessions)
- [Attach](/reference/cli-attach)
- [Archive](/reference/cli-archive)
- [Sacrifice](/reference/cli-sacrifice)
