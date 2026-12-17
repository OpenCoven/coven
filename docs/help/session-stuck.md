---
source_adjacent_reason: "Tracks the local daemon and session recovery steps in the troubleshooting suite in scripts/onboarding-docs-test.mjs."
summary: "Recovering live sessions that no longer respond."
read_when:
  - A session stopped responding
title: "A session is stuck"
description: "What to do when a Coven session looks stuck: attach, inspect the PTY, read the event log, and choose archive or an eligible sacrifice safely."
---

A session can look stuck because the harness is still running, the daemon lost
contact with the process, or the local terminal stopped following output.

Start with read-only checks:

```sh
coven daemon status
coven sessions --plain
```

Find the session id, then attach:

```sh
coven attach <session-id>
```

If output resumes, keep using the attached session. If the session already ended,
`attach` should replay the retained event stream and exit.

## Check daemon health

If no sessions update, verify the daemon:

```sh
coven doctor
coven daemon status
```

When the daemon is stale, restart it:

```sh
coven daemon restart
coven daemon status
```

Then list sessions again:

```sh
coven sessions --plain --all
```

## Safe cleanup choices

Stop a running session while keeping its event log.

```sh
coven kill <session-id>
```

See [platform support](../reference/cli-kill.md#platform-support) for the Windows command and the alternative for v0.5.3.

If kill reports the session is not live even though `coven sessions` says
`running`, the process died externally; `coven daemon restart` marks it
orphaned.

Archive hides a completed session without deleting events:

```sh
coven archive <session-id>
```

Summon restores an archived session:

```sh
coven summon <session-id>
```

Sacrifice permanently deletes only an eligible non-running session without
adopted or historical reserved evidence. It requires an explicit confirmation
flag:

```sh
coven sacrifice <session-id> --yes
```

Do not sacrifice live work. Check `coven sessions --plain --all` first. If the
session has adopted/reserved evidence, keep it and archive it instead; Coven
reports `session adoption evidence is retained; sacrifice is unavailable until
an approved retention/fence contract resolves it`. No release exists in O3.

## When the harness is the issue

If only one harness type gets stuck, run its native setup check:

```sh
codex login
claude doctor
coven doctor
```

Then start a tiny session from a project directory:

```sh
coven run codex "say hello"
```

## What to report

When filing an issue, include:

- `coven --version`
- `coven doctor`
- `coven daemon status`
- The session id prefix and whether `coven attach <session-id>` replays output
- Install method and platform

Redact prompts, paths, and provider account details before sharing.
