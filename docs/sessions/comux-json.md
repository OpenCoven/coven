---
summary: "The on-disk session JSON format that CastCodes and advanced clients can consume."
read_when:
  - Building a client that replays Coven sessions
  - Designing session replay in CastCodes
title: "Session JSON records"
description: "Coven exposes finished sessions as stable JSON records so CastCodes and advanced clients can replay history without the live PTY."
---

Coven exposes finished sessions as stable JSON records that CastCodes and advanced clients can replay without depending on the live PTY. The original comux integration proved this replay shape; CastCodes is now the primary workspace target.

## Shape

```json
{
  "id": "ses_01HQ...",
  "projectRoot": "/absolute/path",
  "cwd": "/absolute/path/subdir",
  "harness": "codex",
  "title": "Fix the failing tests",
  "status": "completed",
  "exitCode": 0,
  "createdAt": "2026-05-15T19:31:02Z",
  "completedAt": "2026-05-15T19:38:55Z",
  "archived": false,
  "events": [
    { "seq": 1, "type": "output", "ts": "...", "payload": "..." },
    { "seq": 2, "type": "metadata", "ts": "...", "payload": { "title": "..." } },
    { "seq": 3, "type": "exit", "ts": "...", "payload": { "code": 0 } }
  ]
}
```

## Retrieval

<Tabs>
  <Tab title="CLI">
    ```bash
    coven sessions --json
    ```
  </Tab>
  <Tab title="Socket API">
    ```http
    GET /api/v1/sessions/:id
    GET /api/v1/events?sessionId=...
    ```
  </Tab>
</Tabs>

## Guarantees

- **Append-only events.** Events for a given session are never rewritten. New events can be added if the session is reopened by summoning.
- **Stable seq.** The `seq` integer is monotonically increasing within a session and survives daemon restarts.
- **ISO-8601 timestamps.** All `ts` and `*At` fields use UTC ISO-8601 with second precision (or finer).
- **Idempotent ids.** Session ids are ULID-like, lexicographically sortable, and never reused.

## What this format is for

- **Replay** — CastCodes and advanced clients can render a finished session without touching the live PTY.
- **Audit** — the event log is enough to reconstruct what the harness saw and emitted.
- **Handoff (future)** — Phase 1 orchestration will include this shape in the handoff payload.

## Related

- [Coven local API](https://docs.opencoven.ai/docs/reference/api)
- [API contract](../API-CONTRACT.md)
