---
title: "Coven local API contract (coven.daemon.v1)"
summary: "The versioned coven.daemon.v1 contract under /api/v1: health negotiation, capability discovery, error envelopes, and additive compatibility rules."
source_adjacent_reason: "Defines the daemon wire contract alongside its Rust route and transport implementations."
read_when:
  - Pinning a client to the daemon contract
  - Checking stable API shapes and error envelopes
description: "The versioned coven.daemon.v1 contract under /api/v1: health negotiation, capability discovery, error envelopes, and additive compatibility rules."
---

# Coven local API contract

> **See also:** the condensed [API contract reference](reference/api-contract.md), which summarizes versioning and links per-topic pages under `docs/daemon/`. This page is the fuller single-page contract.

The Coven daemon API is a public compatibility boundary for comux and external
clients such as external OpenClaw bridge plugin. It travels over same-user local
IPC: `<COVEN_HOME>/coven.sock` on Unix-like hosts, or an owner-only named pipe
selected by `COVEN_HOME` on Windows. Health and `coven daemon status` report
the active endpoint; clients must not construct a Windows pipe name from the
Unix convention.

## Familiar reply attribution

All consumers presenting verified familiar statements or actions must follow the [attribution and continuation requirements](../specs/coven-session-artifacts/TECH.md#familiar-reply-attribution-and-continuation). Treat an attribution as unverified whenever the authority cannot supply the required evidence. The requirement and the profile below grant no access.

### Reply attribution profile (`coven.reply_attribution.v1`)

The daemon records attribution evidence for every `input`, `output`, `cast.summary`, `exit` and `kill` event it writes. Three additive routes let a client cite a reply, check a citation and continue the cited exchange. Existing routes and record shapes are unchanged.

**Negotiation.** `GET /api/v1/health` reports `capabilities.replyAttributionContracts`, a string array. It is `["coven.reply_attribution.v1"]` over owner-local IPC and `[]` over TCP. Older daemons omit it. A client that does not find the exact contract string must not call these routes and must present every attribution as unverified. See [Capability fields](#capability-fields) for the common field list.

**Access.** The routes answer only on owner-local IPC. Every other caller, and every reference that matches nothing, receives the same response:

```json
{ "error": { "code": "attribution_not_found", "message": "No attributable reply matches this request." } }
```

with HTTP `404`. The body never contains an identifier from the request. The routes exist only under `/api/v1`; the unversioned namespace answers `404 not_found`. The author binding is execution evidence recorded at launch; it does not authenticate a principal.

#### `GET /api/v1/attribution/replies/{eventId}`

Mints a reference for one event and resolves it. Only `output` and `cast.summary` events are citable; any other event answers `attribution_not_found`. The response is the resolve response plus `reference`. A `legacy` event returns `reference: null`.

```json
{
  "profile": "coven.reply_attribution.v1",
  "conversationId": "7a3f1e0c-2b4d-4c6e-8f90-a1b2c3d4e5f6",
  "sessionId": "5d15a4e2-6bd4-4f50-bdce-f222073c9482",
  "replyEventId": "f0330aa7-e1c4-4a82-824a-b10046dae500",
  "request": { "kind": "input", "eventId": "c0ffee00-0000-4000-8000-000000000001", "digest": "<sha256 hex>" },
  "author": { "familiarId": "nova", "harness": "claude", "bindingDigest": "<sha256 hex>" },
  "contentDigest": "<sha256 hex>"
}
```

| Field | Meaning |
|---|---|
| `conversationId` | The durable conversation, or `null` for an isolated session. |
| `sessionId`, `replyEventId` | The session and the exact event. |
| `request` | The `input` event the reply answers and its digest, or `{ "kind": "launch" }` when the reply answers the launch prompt. |
| `author` | The familiar and harness the daemon launched, and a digest over both plus the stored execution binding. `familiarId` is `null` when the session has none. |
| `contentDigest` | SHA-256 of the reply payload as stored. |
| `representedRole` | Optional, client-supplied, at most 128 characters. Echoed, never treated as evidence. |

Unknown fields are rejected with `400 invalid_request`.

#### `POST /api/v1/attribution/resolve`

Request: `{ "reference": <reference>, "action": { "receiptEventId": "<event id>" } }`. `action` is optional.

```json
{
  "contract": "coven.reply_attribution.v1",
  "state": "verified",
  "reasons": [],
  "label": "direct_quotation",
  "sessionId": "5d15a4e2-6bd4-4f50-bdce-f222073c9482",
  "conversationId": "7a3f1e0c-2b4d-4c6e-8f90-a1b2c3d4e5f6",
  "author": { "familiarId": "nova", "harness": "claude", "bindingDigest": "<sha256 hex>" },
  "request": { "kind": "launch" },
  "continuation": { "eligible": true },
  "reply": { "eventId": "f0330aa7-e1c4-4a82-824a-b10046dae500", "seq": 1, "kind": "output", "createdAt": "2026-12-09T19:11:48.571313000Z", "payload": { "data": "..." } }
}
```

| `state` | Meaning |
|---|---|
| `verified` | The record, the stored text, the author, the request and the conversation all match. |
| `unverified` | At least one does not. `reasons` lists each of `unsupported_profile`, `not_a_reply`, `session_mismatch`, `conversation_mismatch`, `author_mismatch`, `request_mismatch`, `content_mismatch`, `stored_content_changed`, `stored_request_changed`. |
| `legacy` | The event has no attribution record (reason `no_attribution_record`), or it answers a request that has none (reason `request_unattributed`). `reply` is returned; `author`, `request` and `conversationId` are not. |
| `unavailable` | The record exists and the event was pruned. `reply` is absent. Reason `history_unavailable`. |

`author`, `request` and `conversationId` are always the daemon's own record, not the values in the reference. `reply.payload` is the ordinary event read, with read-time redaction. It is the harness output as the daemon stored it and is not parsed: one event can hold several records, and some of them may not be the familiar's own words (a terminal session echoes typed input; a stream can carry the prompt back). A client must present only the part the payload marks as the familiar's output.

`label` says how to present the event: `direct_quotation`, `attributed_summary`, `represented_role` (present `representedRole` beside `author`, never in its place), `isolated_session_output` or `unverified_historical_text`. The label describes what the daemon holds. Only `state` says whether the reference was verified.

`continuation` is `{ "eligible": true }` or `{ "eligible": false, "reason": ... }` with `not_verified`, `not_a_reply`, `isolated_session`, `session_archived` or `adopted_session`.

When the request has `action`, the response has `action`:

```json
{
  "state": "verified",
  "reasons": [],
  "executor": { "familiarId": "nova", "harness": "claude", "bindingDigest": "<sha256 hex>" },
  "observedResult": { "status": "completed", "exitCode": 0 },
  "receipt": { "eventId": "<event id>", "kind": "exit", "digest": "<sha256 hex>" }
}
```

An action is `verified` only when the reply is verified and `receiptEventId` names an `exit` event of the same session whose stored payload matches its recorded digest and whose `status` is `completed`. It means the execution that produced the reply completed as the daemon observed it. It does not verify any particular deed the text describes.

Otherwise `state` is `unverified` and `reasons` holds one of `reply_not_verified`, `receipt_required`, `receipt_not_found`, `receipt_unverifiable`, `not_an_execution_record`, `receipt_session_mismatch`, `receipt_unavailable`, `receipt_content_changed` or `execution_not_successful`. `execution_not_successful` is a failed exit or a `kill`; it still returns `executor`, `observedResult` and `receipt` so a client can show what happened. Every other reason returns none of the three. The reply keeps its own `state`.

#### `POST /api/v1/attribution/continue`

Request: `{ "reference": <reference>, "prompt": "<non-empty text>" }`.

The daemon resolves the reference and delivers the prompt to the same familiar in the same conversation. A live session receives it as input (`202`, `mode: "input"`). After a restart, the daemon resumes the Home conversation with the recorded familiar and harness (`201`, `mode: "launched"`, `conversation: "resume"`). A session outside Home continues only while it is live.

```json
{
  "ok": true,
  "contract": "coven.reply_attribution.v1",
  "mode": "launched",
  "conversation": "resume",
  "conversationId": "7a3f1e0c-2b4d-4c6e-8f90-a1b2c3d4e5f6",
  "author": { "familiarId": "nova", "harness": "claude", "bindingDigest": "<sha256 hex>" },
  "session": { "id": "..." }
}
```

`session` is the full session record. When the exchange cannot be continued the daemon delivers nothing, starts no new exchange and answers `409`:

```json
{
  "error": {
    "code": "continuation_unavailable",
    "message": "This exchange cannot be continued. Nothing was delivered and no new exchange was started.",
    "details": { "reason": "conversation_not_resumable", "startNew": { "requiresExplicitChoice": true } }
  }
}
```

`details.reason` is one of the `continuation` reasons above, `session_not_live`, `conversation_superseded` (Home has moved to another conversation), `familiar_changed` or `conversation_not_resumable` (the harness no longer holds the history; the rejected resume attempt leaves one `failed` session record and the Home conversation is not rotated). `details.state` carries the resolve state when the reason is `not_verified`. The delivery path's own errors, such as `409 main_session_busy`, pass through unchanged. `conversationId` in a success is the conversation the prompt reached; it differs from the reference only if the harness reported a new native id while resuming, and a client must compare the two.

The client must show that the exchange is unavailable and must start a new one only on an explicit user choice, through the existing launch or main-session routes. `POST /api/v1/main-session/turn` keeps its existing behavior.

## Current stable version

Clients negotiate compatibility with `GET /api/v1/health`. Its `apiVersion`
field is the named contract `coven.daemon.v1`; clients must then check every
capability required by the operation before sending a dependent request.
Capabilities advertise availability and never grant permission.

`GET /api/v1/api-version` is a legacy route-family diagnostic. Its existing
`apiVersion: "v1"` and `supportedApiVersions: ["v1"]` values identify the
`/api/v1/*` route namespace, not the named compatibility contract. Existing
values remain wire-compatible, but new clients must not use this response as
proof of `coven.daemon.v1` support.

- `GET /api/v1/health` exposes `apiVersion: "coven.daemon.v1"`, `covenVersion`, and a machine-readable `capabilities` object.
- Clients should read `/api/v1/health` before assuming any response shape from other endpoints.
- Legacy unversioned routes such as `GET /health` remain early-MVP aliases; new clients should use `/api/v1`.
- Control-plane clients should discover capabilities before sending action ids.
- API errors use structured `{ "error": { "code", "message", "details" } }` envelopes. The separately negotiated session-policy contract also defines a closed HTTP 409 admission refusal, not a launch success.
- Events include a monotonic `seq` cursor for incremental reads.
- Event payloads are redacted by default before API display.

### Reusable Rust client

Rust integrations should use `opencoven-coven-client` (library `coven_client`) rather than compose HTTP over the
daemon transport themselves. Construct a `DaemonEndpoint` only through
`DaemonEndpoint::discover(coven_home)`, then pass it to `DaemonClient::new`.
The public client accepts no URLs or arbitrary socket/pipe paths, exposes only
known `/api/v1/*` operations, caps response bodies at 4 MiB, and negotiates
health before dependent operations. Negotiation is bound to a transport peer
fingerprint. If the daemon endpoint is replaced, the next dependent operation
fails before sending request bytes and clears the cached negotiation. Call
`health` again, re-check capabilities, and then decide whether to retry; the
client never replays a mutation automatically.

On Unix, discovery accepts only the current user's private
`<COVEN_HOME>/coven.sock`. On Windows, it derives only Coven's owner-only pipe
for the supplied private Coven home, then verifies that the pipe owner is the
current user and that its DACL is exactly Coven's owner-rights `GENERIC_ALL`
rule. During an upgrade, it may use a legacy pipe recorded in the private
`daemon.json` only when the file and recorded pipe pass the same owner-only
validation and the name matches Coven's fixed pipe-name shape. The daemon
status must also match the historical deterministic pipe name for the selected
`COVEN_HOME`; copying a protected status file between profiles is rejected.
The daemon remains responsible for creating that descriptor.
`ClientError::Daemon` preserves the HTTP status and `error.code`,
`error.message`, and `error.details` from a structured daemon failure.

`coven.daemon.v1` session routing predates URL-component semantics. The daemon
does not percent-decode session ids: path routes consume the raw remainder
between `/sessions/` and an action suffix, and `GET /events` reads the raw
`sessionId` query value up to the next `&`. A literal `%2F` therefore names
`%2F`, while `engine/42` remains a reachable id. Changing those bytes under the
same named contract would retarget mixed-version mutations.

The typed client emits representable ids verbatim. It rejects empty ids,
whitespace, control characters, and `?` in path-routed ids because the
inherited HTTP request line cannot preserve them; the events query rejects
empty ids, whitespace, control characters, and `&`. Session detail ids that
collide with inherited nested route suffixes (`/handoffs`, `/log`, `/events`,
or `/artifacts/`) are not exposed by that typed operation. These are inherited
`v1` routing limitations, not a new id grammar.

The typed session listing carries `limit`, the opaque page `cursor`, and
`includeArchived`, mirroring the query the daemon already serves (see
[Session list pagination (`v1`)](#session-list-pagination-v1)). It rejects a
cursor outside the daemon's URL-safe base64 alphabet before sending, so a
corrupted or hand-composed value cannot smuggle a separator into the request
target. Setting none of the three requests the inherited unpaginated array;
setting any of them requests the envelope.

### Host folder sync

The daemon advertises `capabilities.hostSync: true` over owner-local IPC. An absent or false value means clients must stop before sending a host operation. TCP requests to the host routes return a structured 403. File contents travel exclusively through the authenticated peer protocol.

| Method and route | Request | Successful response |
| --- | --- | --- |
| `POST /api/v1/host/init` | `{"root":"/absolute/folder"}` | `{"ok":true}` |
| `POST /api/v1/host/connect` | `{"url":"http://127.0.0.1:8765","tokenFile":"/absolute/private/token"}` | `{"ok":true}` |
| `POST /api/v1/host/sync` | Empty | HTTP 202 and `{"id":"<uuid>"}` |
| `POST /api/v1/host/result` | `{"id":"<uuid>"}` | HTTP 202 and `null` while running, then HTTP 200 with the sync result or `{"ok":true}` for a completed resolution |
| `GET /api/v1/host/status` | Empty | Local state including phase, pending work, conflicts, retained recovery paths and `previousVersions` for displaced files |
| `POST /api/v1/host/watch` | Empty | Latest reconciliation result, or `{"phase":"syncing"}` before the first result |
| `POST /api/v1/host/resolve` | `{"path":"files/note","resolution":"local"}`, `"remote"` or `{"merged":"/absolute/file"}` for the resolution | HTTP 202 and `{"id":"<uuid>"}` |

The routes above select demo. For a named Castle, use the same methods and request bodies at `/api/v1/host/castles/<id>/<operation>`, including when polling a ticket. Status includes the selected `castle` ID. An older daemon returns an unknown-route error for named operations.

Within each Castle, the daemon runs sync and resolution operations one at a time. Each resolution receives its own ticket and preserves submission order. Consecutive sync requests can share a run. A sync submitted after a resolution observes its outcome. While these operations are active, configuration changes return 409. Each Castle retains tickets for its 32 most recent completed runs in this daemon instance. An expired or unknown ticket returns 404. The daemon polls every two seconds while a watcher is present, with backoff up to 30 seconds when offline. A watcher renews its eight-second lease through the watch route. Outstanding transfers finish after the last watcher leaves.

Host routes use the structured error envelope. Invalid JSON, unknown fields and invalid run ticket syntax return `400 invalid_request`. A non-owner transport returns `403 owner_local_required`. Unknown routes and expired or unknown tickets return `404 not_found`. An unsupported method returns `405 method_not_allowed`. Operation failures such as a full queue, configuration contention or failed resolution return `409 host_sync_failed`. A Castle folder that equals, contains or lies inside a familiar workspace returns `409 host_root_overlaps_workspace` from `init` and from the result of every later sync or resolution; a watcher sees the same value as `code` in the reconciliation result. The daemon reads the familiar roster on each run, so a workspace configured after the folder was bound blocks the next run. If the roster or a workspace path cannot be read, the same operations return `409 host_workspace_check_failed`. Neither refusal writes to the folder. A missing worker returns `503 unavailable`. A reconciliation result can report `offline` or `needs attention` in a successful result response. Inspect its `phase` and `error` before treating the folder as synchronized.

The daemon stores the demo database in the `host` subdirectory of its profile. Named databases and their private recovery stores live under `castles/<id>` within the same state directory. On Linux the default profile recognizes a stopped Python client's existing `~/.local/state/coven-host/client/client.sqlite` when the new profile has no client database. A daemon launched with `COVEN_HOST_STATE` set to an absolute state directory uses that directory.

### Mobile connection observations

`POST /api/v1/internal/mobile/connections` is an owner-local diagnostic read handled by the mobile runtime. An empty JSON object selects relay for compatibility; `{"transport":"direct"}` or `{"transport":"relay"}` explicitly selects an ingress. Unknown fields, malformed bodies and unknown transports return 400. A successful response contains exactly `state` and `transport`, with state chosen from `offline`, `connecting`, `authenticating`, and `online`. Other methods return 405. TCP/mobile ingress cannot dispatch the diagnostic. It does not create enrollment, mutate authorization or authorize an application action.

The result is a live aggregate for the selected transport: online takes precedence over authenticating, then connecting, then offline. Failed/cancelled attempts cannot clear another live channel. An absent mobile runtime reports offline. No device identifiers, room identifiers, keys, URLs or raw errors are returned. A channel may be online while current policy rejects its next request.

`coven doctor --json` adds `mobileRelayConnection` and `mobileDirectConnection`, each with that coarse shape or null when the running daemon cannot supply a valid observation. Prose reports the same states or unavailable. A stopped daemon reports offline; stale daemon state remains unavailable. These observations do not affect existing health/exit-code checks. Unix probes validate private socket discovery and bound response waits to 500 ms. Windows probes use the same budget across owner-only pipe discovery, health negotiation and the bound diagnostic request. Native Windows acceptance remains separately verified by Windows checks.

The reusable Rust client exposes `DaemonEndpoint::discover_until` and `DaemonClient::request_json_until` for callers needing a tighter absolute deadline. The latter retains health-version negotiation, structured-error requirements, owner/instance binding, request size limits and no automatic replay. Caller deadlines can shorten the existing discovery/request maxima, never extend them. Filesystem metadata remains subject to the host filesystem's normal trust and scheduling constraints.

## `GET /api/v1/health`

`GET /api/v1/health` returns daemon reachability, the named contract version, coven version, and machine-readable capabilities.
`covenVersion` is the daemon's **build identity** — the release tag the binary was stamped with, carrying any `git describe` distance/commit/dirty suffix for a source build, or `unknown` when no version could be resolved. Treat it as an opaque build label, not a contract version: negotiate compatibility on `apiVersion` and `capabilities`.


```json
{
  "ok": true,
  "apiVersion": "coven.daemon.v1",
  "covenVersion": "0.4.2",
  "capabilities": {
    "hostSync": true,
    "sessions": true,
    "events": true,
    "travel": true,
    "scheduler": true,
    "hub": true,
    "executorDispatch": true,
    "eventCursor": "sequence",
    "structuredErrors": true,
    "sessionHandoff": true,
    "sessionLaunchPolicy": true,
    "sessionClaudeWriteScope": true,
    "sessionDispatch": true,
    "mainSessionReadOnly": true,
    "afs": true,
    "afsMount": false,
    "afsCommit": true,
    "afsCommitDryRun": true,
    "afsCommitReceipt": true,
    "executionBindingContracts": ["psyche.execution_binding.v1"],
    "requestAdoptionContracts": ["psyche.request_adoption.v1"],
    "adoptionResolutionContracts": [],
    "adoptionResolutionAuthorityId": null,
    "adoptionResolutionRetention": null,
    "sessionPolicyContracts": ["coven.session-policy.v1"],
    "replyAttributionContracts": ["coven.reply_attribution.v1"]
  },
  "daemon": {
    "pid": 12345,
    "startedAt": "2026-05-09T06:43:00Z",
    "socket": "<local IPC endpoint>",
    "processCreationTime": "134157822123456789"
  },
  "eventWriter": {
    "state": "healthy",
    "queuedBytes": 0,
    "capacityBytes": 2097152,
    "droppedOutputEvents": 0,
    "droppedOutputBytes": 0,
    "connectionOpens": 1,
    "transactions": 42,
    "committedEvents": 513
  },
  "hub": {
    "role": "hub",
    "hubId": "hub_01J...",
    "nodesTotal": 2,
    "nodesAvailable": 1
  }
}
```

`processCreationTime` is an optional Windows-only process fingerprint. It is a
decimal string so the full 64-bit FILETIME survives JSON consumers; clients
must continue to accept records and health responses that omit it.

If the daemon metadata is unavailable, `daemon` may be `null`. When present,
`daemon.socket` reports the active local IPC endpoint. The `hub` block reports
the daemon's control-plane role and node availability summary; full node detail
lives at `GET /api/v1/hub/status`.

`eventWriter` is present for the daemon-owned live-session runtime. Its
`state` is `healthy`, `pressured`, or `failed`. A pressured writer reports raw
output that could not enter the byte-bounded queue; lifecycle, tool, error, and
exit events reserve capacity and are not dropped for pressure. Raw output is
the only lossy class. Each contiguous pressure episode produces one ordered
`output_truncated` event for the affected session, inserted immediately before
that session's next accepted event; the marker's `created_at` is the first
rejected chunk timestamp. Global writer counters remain in the health payload.
A failed writer includes `lastError`; clients should surface it as degraded
persistence rather than treating the daemon's liveness as successful event
durability.

### Capability fields

The health example contains all 26 common capability fields.

Windows adds the optional 27th capability field, `lifecycleShutdown: "observed-workers-v1"`, alongside these 26 common fields. Older Windows daemons and non-Windows daemons omit it. Unknown values or types fail closed and do not permit legacy termination.

| Field             | Type    | Description                                                       |
|-------------------|---------|-------------------------------------------------------------------|
| `hostSync` | boolean | Host folder sync is available over owner-local IPC. Always `false` over TCP. Treat a missing field as unavailable. |
| `sessions`        | boolean | Sessions API (`/sessions`, `/sessions/:id`) is available.        |
| `events`          | boolean | Events API (`/events`) is available.                             |
| `travel`          | boolean | Travel profile, delta, and state APIs are available.             |
| `scheduler`       | boolean | Scheduler decision and recovery APIs are available.              |
| `hub`             | boolean | Hub control-plane APIs (node registry, routing, queues) are available. |
| `executorDispatch`| boolean | Hub-outbound executor poll/dispatch APIs are available.          |
| `eventCursor`     | string  | Cursor type supported; `"sequence"` means `afterSeq` is stable.  |
| `structuredErrors`| boolean | Errors use the `{ error: { code, message, details } }` shape; session-policy admission decisions have their separately negotiated refusal shape. |
| `sessionHandoff` | boolean | Durable generation-fenced session handoff routes are available. |
| `sessionLaunchPolicy` | boolean | Owner-gated local IPC accepts the exact unattended Codex launch policy. Always `false` over TCP. |
| `sessionClaudeWriteScope` | boolean | Owner-local IPC accepts the separate Claude `writeScope` v1 shape. Always `false` over TCP. This advertises parsing, not a qualified local executable or a grant. |
| `sessionDispatch` | boolean | Owner-local IPC accepts `POST /api/v1/dispatched-sessions`. Always `false` over TCP. This advertises the route, not that a harness can enforce a requested permission. |
| `mainSessionReadOnly` | boolean | `POST /api/v1/main-session/turn` accepts `permission: "read-only"` and fixes it on the scope. `true` on every transport. Older daemons ignore the field and launch without it, so a client must see `true` before it sends one. See [Read-only scopes](#read-only-scopes). |
| `sessionPolicyContracts` | string array | Refusal-only admission contracts. Currently `["coven.session-policy.v1"]` over owner-local IPC and `[]` over TCP. Missing on older daemons; absence means unavailable. This is not a supported enforcement profile, identity proof, or grant. |
| `afs` | boolean | The AFS route family is available. |
| `afsMount` | string or `false` | Active mount backend, or `false` when mount-backed access is unavailable. |
| `afsCommit` | boolean | AFS deltas can be materialized into a Git branch. |
| `afsCommitReceipt` | boolean | Only owner-local IPC supports the session-bound receipt read. TCP returns `false`. A missing field means unsupported. |
| `afsCommitDryRun` | boolean | AFS commit accepts the side-effect-free `dryRun` contract. |
| `executionBindingContracts` | string array | Psyche execution-binding contract names this daemon accepts. Currently `["psyche.execution_binding.v1"]`. This remains the additive O2 capability field, including for O2-only bound kill integrations. See [Psyche execution binding contract (`v1`)](#psyche-execution-binding-contract-v1). |
| `requestAdoptionContracts` | string array | Psyche request-adoption contract names accepted by the dedicated adopted launch/input routes. Currently `["psyche.request_adoption.v1"]`. This O3 value advertises the composite adopted-route contract, including its mandatory per-request exact O2 proof. The bundled adopted client checks this exact value before POST and does not independently gate those methods on `executionBindingContracts`; absence, malformed data, or an unsupported value fails locally without legacy fallback. See [Psyche request-adoption contract (`v1`)](#psyche-request-adoption-contract-v1). |
| `adoptionResolutionContracts` | string array | A ready owner-local daemon advertises `["psyche.adoption_resolution.v1"]`. The example shows the empty list returned without a ready authority. |
| `adoptionResolutionAuthorityId` | string or null | Canonical UUID of the ready store authority. Persist it before dispatch. A missing id leaves outstanding requests unresolved. |
| `adoptionResolutionRetention` | string or null | Exactly `indefinite` for the ready contract. No other value qualifies. |
| `replyAttributionContracts` | string array | Currently `["coven.reply_attribution.v1"]` over owner-local IPC and `[]` over TCP. |
| `lifecycleShutdown` | optional string | Windows only. Currently `"observed-workers-v1"`. Omitted on other platforms and older daemons; see [Windows lifecycle shutdown](#windows-lifecycle-shutdown). |

## AgentFS commit receipt

After negotiating `afsCommitReceipt`, use `GET /api/v1/afs/sessions/{id}/receipt?sessionId={sessionId}` over owner-local IPC. TCP and unversioned requests receive 404. The ID must identify an AgentFS delta bound to the requested daemon session. The response includes `id`, `sessionId`, `provenanceHighWater`, `state` and `commit`. Compare the binding and revision before presenting a patch with a receipt. Only `recorded` carries a Git object ID, for a committed delta whose latest successful materialization matches its current provenance. The other states (`missing`, `stale` and `failed`) supply no commit. A materialization record establishes neither human approval nor a connection to any Ward proposal.

## Windows lifecycle shutdown

The Windows stop client retains the authenticated daemon process HANDLE and opens a new owner-validated pipe bound to the same PID and process creation time. It sends `POST /api/v1/internal/lifecycle/shutdown` with `apiVersion: "coven.daemon.v1"` and the exact `daemon` object obtained from authenticated health. The daemon validates the serving identity before accepting shutdown; this internal owner-local route grants no TCP or mobile authority.

When health advertises `lifecycleShutdown: "observed-workers-v1"`, the client requires HTTP `202` with `ok: true`, the exact named `apiVersion`, `capabilities.structuredErrors: true`, the exact lifecycle contract, and the same `daemon` object. This acknowledgement accepts shutdown; it is not a stopped receipt. The client retains the pipe and process HANDLE and waits for daemon exit within its original two-second lifecycle deadline. The daemon observes owned mobile-worker exit and joins cleanup before releasing ownership. A timeout, malformed response, identity change, or required-contract refusal never permits root-termination fallback or status clearing. Legacy root termination is allowed only when the capability is absent and the authenticated same-instance pipe explicitly returns `404` or `405`; an absent capability alone is insufficient.

## Structured error envelope

```mermaid
flowchart TD
  Req[Incoming request] --> Parse{Parse + version check}
  Parse -- bad shape --> ErrInvalid["400 invalid_request"]
  Parse -- unknown version --> ErrInvalid
  Parse -- ok --> Route{Route exists?}
  Route -- no --> ErrNotFound["404 not_found"]
  Route -- yes --> Validate{Field validation}
  Validate -- cwd outside root --> ErrInvalid
  Validate -- unknown harness/action --> ErrInvalid
  Validate -- ok --> Action{Resource lookup}
  Action -- session missing --> ErrSession["404 session_not_found"]
  Action -- session not live --> ErrLive["409 session_not_live"]
  Action -- launch (PTY/pipe spawn, init write, harness startup) fails --> ErrLaunch["500 launch_failed"]
  Action -- send_input fails --> ErrSend["500 send_input_failed"]
  Action -- kill_session fails --> ErrKill["500 kill_failed"]
  Action -- runtime down --> ErrRuntime["503 runtime_unavailable"]
  Action -- internal panic --> ErrInternal["500 internal_error"]
  Action -- ok --> Success[Documented success shape]

  ErrInvalid & ErrNotFound & ErrSession & ErrLive & ErrLaunch & ErrSend & ErrKill & ErrRuntime & ErrInternal -->|"{ error: { code, message, details } }"| Client[Client branches on code]
```

API errors use the following stable envelope. Clients must branch on `error.code`, not `error.message`. A valid restricted session-policy request instead receives the explicitly documented HTTP 409 admission-refusal decision below; it is never an accepted launch:

```json
{
  "error": {
    "code": "session_not_found",
    "message": "Session was not found.",
    "details": {
      "sessionId": "abc-123"
    }
  }
}
```

`details` is optional and included when extra context is useful.

### Stable error codes

| Code                   | HTTP status | Description                                      |
|------------------------|-------------|--------------------------------------------------|
| `not_found`            | 404         | Generic route not found.                         |
| `invalid_request`      | 400 or 404  | Malformed request, unknown harness id, missing required field, or unsupported API version. |
| `forbidden`            | 403         | The request asks TCP to exercise an owner-local-IPC-only capability such as `launchPolicy`. |
| `session_policy_expired` | 409 | The restricted request's admission deadline is at or before server admission time. This is a structured error, not a correlated refusal or a running-process lease. |
| `transport_forbidden`  | 403         | A proposal read or mutation was sent over optional loopback TCP instead of owner-gated local IPC. |
| `ward_audit_capacity_exceeded` | 507 | The append-only Ward ledger or its WAL has no reserved durable capacity; no new mutation is admitted. |
| `session_not_found`    | 404         | Session id does not exist.                       |
| `harness_not_found`    | 404         | `GET /capabilities/:harnessId`: harness id is not a known capability scan target. |
| `session_not_live`     | 409         | Session exists but is not running.               |
| `project_root_violation`| 400        | Reserved. Cwd-outside-root currently emits `invalid_request` with the violation message in the body; promoting to its own code would let clients branch without parsing prose. |
| `pty_spawn_failed`     | 500         | Reserved. PTY spawn failures currently emit `launch_failed`; promoting to its own code would let clients distinguish "the PTY couldn't open" (likely a host issue) from "the harness CLI errored at startup" (likely an auth/config issue). |
| `launch_failed`        | 500         | Daemon accepted the launch payload but runtime establishment or immediate launch-status persistence failed. A legacy unbound launch includes `details.sessionId` for its inserted row. A synchronous adopted postcommit failure instead has marker-only details `{"adopted":true,"delivery":"not_asserted"}`; its conditional `created -> failed` transition may lose to an authoritative `idle` or terminal status, or itself fail to persist. |
| `maintenance_locked`   | 423         | A valid repository maintenance owner is draining or holds the common-directory gate. `details.owner` carries its fenced generation and deadline. |
| `maintenance_state_invalid` | 423  | The repository maintenance protocol contains malformed or ambiguous state. Coven fails closed rather than launching a writer. |
| `maintenance_gate_unavailable` | 423 | Coven could not establish a repository maintenance writer intent. |
| `send_input_failed`    | 500         | Daemon accepted the input payload but the runtime write failed (closed pipe, killed process, IO error). Legacy input includes `details.sessionId`; a synchronous adopted postcommit failure instead has marker-only details `{"adopted":true,"delivery":"not_asserted"}`. |
| `kill_failed`          | 500         | Daemon accepted the kill request but the runtime signal/kill call failed (permission, missing process, IO error). `details.sessionId` is the affected session. |
| `runtime_unavailable`  | 503         | The session runtime is unavailable.              |
| `internal_error`       | 500         | Unexpected internal error.                       |
| `raw_artifacts_disabled` | 403       | Raw artifact retrieval was requested without explicit raw artifact persistence enabled. |
| `raw_artifact_requires_raw_flag` | 400 | Raw artifact retrieval omitted the required `raw=1` query flag. |
| `artifact_not_found`   | 404         | Sensitive artifact id does not exist for the session. |
| `travel_profile_not_found` | 404     | Travel profile id does not exist.                |
| `travel_profile_expired` | 409       | Travel profile is expired and cannot accept deltas. |
| `source_hub_mismatch`  | 409         | Delta source hub does not match the travel profile source hub. |
| `no_scheduler_target`  | 409         | No available scheduler node matches the requested capabilities and policy. |
| `scheduler_decision_not_found` | 404 | Scheduler decision id does not exist.            |
| `scheduler_loop_not_found` | 404     | Scheduler loop state does not exist.             |
| `node_not_found`       | 404         | Node id does not exist in the hub registry.      |
| `node_unavailable`     | 409         | Requested assignment target node is not available. |
| `node_missing_capabilities` | 409    | Requested assignment target node lacks required capabilities. |
| `job_not_found`        | 404         | Job id does not exist in the hub queue.          |
| `job_already_queued`   | 409         | A job with the same id already exists in the global queue. |
| `job_not_assignable`   | 409         | Job has already reached a terminal state.        |
| `no_available_node`    | 409         | No available registered node satisfies the job's required capabilities. |
| `session_id_conflict`  | 409         | `POST /sessions/external`: a daemon-managed (non-external) session with the supplied id already exists. |
| `not_external_session` | 422         | `POST /sessions/:id/complete`: the session exists but is not an external session. Use `POST /sessions/:id/kill` for daemon-managed sessions. |
| `external_session_not_killable` | 422 | `POST /sessions/:id/kill`: the session is external and not managed by the daemon; use `POST /sessions/:id/complete` instead. |
| `execution_binding_invalid` | 400   | A launch-time `executionBinding` (or its nested `parent`) is malformed, missing a required member, or carries an unknown/extra member; a bound-mutation proof is malformed or carries an unknown/extra member; a launch cross-field rule (root/child) or canonical-familiar-presence rule fails; or an external-session registration supplies `executionBinding` at all. Missing/incomplete proof members on adopted input, legacy bound input, and bound kill instead use `execution_binding_required`. See [Psyche execution binding contract (`v1`)](#psyche-execution-binding-contract-v1). |
| `execution_binding_unsupported` | 400 | A complete binding has a string `executionBinding.contract` value other than `psyche.execution_binding.v1`. A malformed member type is `execution_binding_invalid` at the parser container instead. |
| `execution_binding_required` | 400 | Adopted input, legacy bound input, or bound kill omits `executionBinding` or supplies an incomplete proof. An absent proof or missing root member names `executionBinding`; a missing member inside non-null `parent` names the parser's `executionBinding.parent` container path. |
| `execution_binding_expired` | 409  | A genuinely new adopted launch/input, whose adoption is absent after replay/conflict prechecks, references an elapsed `executionBinding.expiresAt`. Exact adopted launch/input replay and bound kill are explicitly exempt. |
| `execution_binding_mismatch` | 409 | A complete, syntactically valid bound request proof byte-differs from the stored binding on at least one field, including parent correlation. Malformed shape, contract, or digest is invalid/unsupported rather than a mismatch. This also covers a bound launch whose `executionBinding.familiarId` does not exact-match the canonical `FamiliarContext.id` resolved from top-level `familiarId`. `details.fields` names only the first mismatched field path, never a value. |
| `request_adoption_required` | 400 | An adopted route omitted `requestAdoption`, or a legacy bound launch/input omitted it after O2 validation. Supplying `requestAdoption` where the legacy route forbids it is instead `request_adoption_invalid` at `requestAdoption`. |
| `request_adoption_invalid` | 400 | `requestAdoption` has the wrong shape or syntax, is used at an invalid location (including a legacy bound route that supplies it), lacks a binding, or its launch digest differs from the binding digest. |
| `request_adoption_unsupported` | 400 | `requestAdoption.contract` is not `psyche.request_adoption.v1`. |
| `request_adoption_conflict` | 409 | A global request key or five-field launch attempt scope is already retained for a non-identical identity. |
| `event_preflight_failed` | 500 | A new adopted input could not check event-writer capacity before adoption. Details are omitted. |
| `input_lease_release_failed` | 500 | The adopted-input lease could not be released after adoption. Details are the marker-only adopted postcommit shape. |
| `input_coordination_failed` | 500 | Runtime input coordination failed after adoption. Details are the marker-only adopted postcommit shape. |
| `event_persistence_failed` | 500 | The adopted input event could not be persisted after adoption. Details are the marker-only adopted postcommit shape. |
| `main_session_not_found` | 404 | No main-session pointer exists for the requested scope; send a first turn with `projectRoot`. |
| `main_session_mismatch` | 409 | A turn named a `harness`, `familiarId`, `projectRoot`, or `permission` that differs from the existing pointer, or a reset named a different `permission`. `details.fields` lists them. Reset to change them, except `permission`, which is fixed: use another scope. |
| `unsupported_main_session_permission` | 400 | A read-only scope was asked to run on a harness other than Claude. `details.permission` and `details.harness` echo the request. Nothing was created or changed. |
| `main_session_permission_unenforceable` | 409 | The project settings of a read-only scope define hooks, plugins, or helper commands, or cannot be read. The message names the file. Nothing was delivered or started. |
| `main_session_project_root_missing` | 409 | The pointer predates project roots and cannot relaunch; reset it with `projectRoot`. |
| `dispatch_permission_unsupported` | 400 | A dispatch named an unknown permission, one its harness cannot enforce, or `read-only` for an interactive launch. `details.harness`, `details.permission` and `details.launchMode` echo the request. Nothing was reserved or started. |
| `project_root_reserved` | 409 | The canonical project root conflicts with a root a dispatch holds, or, for a dispatch, with any active session. `details.sessionId` names the holder; `details.requestId` is present when the holder was dispatched. Returned by the dispatch route and by every route that starts a session. Nothing was reserved or started. |
| `dispatch_request_conflict` | 409 | A dispatch reused a `requestId` with a different request, or its original session no longer exists. `details.requestId` echoes it. Nothing is launched. |

## Capability catalog shape (`v1`)

`GET /api/v1/capabilities` returns the daemon/control-plane capability catalog. This is the intended intake-client discovery surface for deciding which actions to show or route through Coven after compatibility negotiation.

```json
{
  "capabilities": [
    {
      "id": "coven.control.actions",
      "label": "Coven control-plane action router",
      "adapter": "coven-daemon",
      "status": "available",
      "policy": "allow",
      "actions": ["coven.capabilities.refresh"]
    },
    {
      "id": "coven.travel",
      "label": "Travel profiles and offline delta reconciliation",
      "adapter": "coven-daemon",
      "status": "available",
      "policy": "allow",
      "actions": []
    },
    {
      "id": "coven.scheduler",
      "label": "Multi-host scheduler decisions and recovery",
      "adapter": "coven-daemon",
      "status": "available",
      "policy": "allow",
      "actions": []
    },
    {
      "id": "desktop.automation",
      "label": "Desktop automation adapters",
      "adapter": "desktop-use",
      "status": "planned",
      "policy": "requiresApproval",
      "actions": []
    }
  ]
}
```

Known enum values in `v1`:

- `status`: `available`, `planned`
- `policy`: `allow`, `requiresApproval`

Clients should ignore unknown future capability ids and action ids unless they explicitly support them.

Capability entries may also carry an optional `variantNegotiation` object. It
is currently present only on `coven.automations`, where its value is the exact
typed projection of
[`spec/coven-automations/v1/capabilities.json`](../spec/coven-automations/v1/capabilities.json),
including `version`, `contractProfile`, `supported`, `experimental`, `refused`,
and `negotiationRules`. Entries without variant negotiation omit the field, so
the catalog remains distinct from the harness manifests below.

The `coven.automations` entry also carries `missionEnvelopes`, the runtime
envelopes a mission submit may name, each with the descriptor digest the submit
check enforces:

```json
"missionEnvelopes": [
  {
    "id": "r0-read.1",
    "descriptorDigest": { "algorithm": "sha256", "canonicalization": "jcs-rfc8785", "value": "<64 hex>" }
  }
]
```

A submit naming any other envelope or digest is refused with
`CAPABILITY_UNSUPPORTED`, and `details.supportedEnvelopes` repeats this list.
Other entries omit the field. See
[the mission contract](architecture/coven-automations-missions.md).

## Harness capability manifests (`v1`)

Distinct from the control-plane catalog above, `GET /api/v1/capabilities/harnesses` returns what each installed harness brings (global instructions, skills, plugins) plus Coven-owned skills, and `GET /api/v1/capabilities/:harnessId` returns a single harness's manifest. Both accept `?refresh=1` to invalidate the 5-minute scan cache. This surface keeps the snake_case field names pinned by `specs/coven-harness-capabilities/`:

```json
{
  "coven_skills": [],
  "harness_capabilities": [
    {
      "harness_id": "codex",
      "scanned_at": "2026-07-15T12:00:00Z",
      "global_instructions": { "present": false },
      "skills": [],
      "plugins": [],
      "warnings": []
    }
  ],
  "scanned_at": "2026-07-15T12:00:00Z"
}
```

Uninstalled harnesses return empty manifests, never errors. Unknown harness ids on `/capabilities/:harnessId` return `404 harness_not_found`. `harnesses` is a reserved path segment, never a harness id. See [Capabilities endpoint](reference/api-capabilities.md) for the full reference.

## Memory dashboard read shapes (`v1`)

The memory read surface is additive to the existing observability list:

- `GET /api/v1/memory` returns summary rows;
- `GET /api/v1/memory/overview` returns counts and capability state;
- `GET /api/v1/memory/:id` returns one validated detail row.

The list preserves its original `familiar_id`, `title`, `path`, `updated_at`,
and `excerpt` fields, and adds the same authoritative `source` object returned
by detail. `path` is relative to the memory root and exists for CLI
compatibility; it is never absolute. The opaque UUID `id` is stable while the
relative file identity is stable. Browser-facing adapters should omit `path`
from their DTOs.

Memory enumeration is metadata-only. It accepts UTF-8 familiar directory names
and UTF-8 `.md` file names whose directory entries are regular files. Confirmed
non-UTF-8 names, symlinks, Windows reparse points, non-files/non-directories,
and entries that disappear during enumeration are excluded. Unexpected
iterator, directory-open, or entry-metadata errors fail the request instead of
returning a partial or empty success. If two accepted entries ever produce the
same opaque id, the request fails closed instead of returning an ambiguous id.
The list then reads each accepted file through a no-follow,
directory-relative handle to build its excerpt. If that body is unavailable,
invalid UTF-8, or larger than 4 MiB, the metadata-valid row remains in the list
with an empty `excerpt`; other valid rows are still returned.

```json
[
  {
    "id": "d251bc66-3e45-5d03-8d78-1e76919642f9",
    "familiar_id": "sage",
    "title": "notes",
    "path": "sage/notes.md",
    "updated_at": "4m ago",
    "updated_at_iso": "2026-07-26T09:56:00Z",
    "excerpt": "Durable fact.",
    "source": {
      "kind": "coven-origin",
      "label": "Coven origin"
    },
    "privacy_classification": null,
    "reveal_required": null,
    "verification_state": "unknown"
  }
]
```

The overview uses the same metadata-only enumeration and does not read any file
bodies. A structurally valid entry is therefore counted even when its body is
invalid UTF-8 or too large for list/detail reads. The overview does not
translate unavailable metadata into zero or healthy:

```json
{
  "generated_at": "2026-07-26T10:00:00Z",
  "totals": {
    "entries": 1,
    "familiars": 1,
    "verified": 0,
    "needs_review": 0,
    "unknown": 1
  },
  "last_updated_at": "2026-07-26T09:56:00Z",
  "capabilities": {
    "detail": true,
    "verification": false,
    "attestation_metadata": false,
    "supersession_history": false,
    "mutations": false
  },
  "verification": {
    "state": "unavailable",
    "checked_at": "2026-07-26T10:00:00Z",
    "manifest": null,
    "index": null,
    "issues": []
  }
}
```

Detail accepts only a UUID returned by the list. It enumerates metadata, opens
only the matching entry through a no-follow directory-relative handle,
validates that exact handle as a regular file, and reads from that same handle.
It returns content without a path:

```json
{
  "id": "d251bc66-3e45-5d03-8d78-1e76919642f9",
  "familiar_id": "sage",
  "title": "notes",
  "updated_at": "2026-07-26T09:56:00Z",
  "source": {
    "kind": "coven-origin",
    "label": "Coven origin"
  },
  "content": "Durable fact.",
  "content_format": "markdown",
  "privacy": {
    "classification": null,
    "reveal_required": null,
    "reason": "privacy taxonomy unavailable"
  },
  "verification": {
    "state": "unknown",
    "reason": "verification metadata unavailable"
  },
  "attestation": null,
  "supersession": {
    "supersedes": null,
    "superseded_by": null
  }
}
```

Detail content must be UTF-8 and no larger than 4 MiB (4,194,304 bytes).
Malformed ids return `400 invalid_request`; well-formed ids that do not resolve,
or entries that disappear or become an unsafe target before the validated
open, return `404 memory_not_found`. Permission failures, unexpected open
failures, and metadata/read failures on an already-opened handle return
`503 memory_content_unavailable`. Its error details contain only `memoryId`;
filesystem errors and paths are never exposed. Oversize content returns
`413 memory_content_too_large` with `details.maxBytes`; invalid UTF-8 returns
`422 memory_content_invalid`. Until the promotion privacy contract provides a
classification, clients must treat `classification: null` and
`reveal_required: null` as requiring explicit reveal.

## Control action shape (`v1`)

`POST /api/v1/actions` accepts a policy-shaped action envelope. The daemon validates the action id before any adapter work is allowed.

```json
{
  "action": "coven.capabilities.refresh",
  "origin": "external-client",
  "intentId": "intent-1",
  "args": {}
}
```

Immediately completed safe actions return `200`:

```json
{
  "ok": true,
  "accepted": true,
  "action": "coven.capabilities.refresh",
  "status": "completed",
  "event": {
    "kind": "capabilities.refreshed",
    "action": "coven.capabilities.refresh",
    "origin": "external-client",
    "intentId": "intent-1",
    "payload": { "capabilities": 5 }
  }
}
```

Automation mutations (including legacy actions) require owner-local IPC on
both `/actions` and `/api/v1/actions`. Loopback TCP does not establish daemon
ownership. Refusal is `403` with the typed `AUTHORITY_REQUIRED` error, before
opening the store, reserving an adoption key, replaying a stored result, emitting
an event, or dispatching runtime work. Caller-supplied `origin`, `intentId`, or
identity fields do not grant authority.

Automation reads that expose sensitive content are owner-local too:

- definition reads, which return prompts: `coven.automations.list`, `.get`,
  `.definition.list.v1` and `.definition.get.v1`;
- run reads, which return `logJson`: `.runs`, `.run.history.v1`, `.run.get.v1` and
  `.occurrence.get.v1`;
- receipt reads;
- `.occurrence.leases.v1`, which returns minimized owner references and lease diagnostics;
- `.events.read.v1` and `.events.subscribe.v1`, because each event page issues a
  stored resume checkpoint.

Over TCP these return the same `403 AUTHORITY_REQUIRED` without reading the store.
Only scheduling and health diagnostics remain readable over loopback TCP:
`.health`, `.definition.health.v1`, `.scheduler.status.v1`, `.occurrence.list.v1`
and `.occurrence.history.v1`. Any other automation action, including an unknown
one, requires owner-local IPC before action validation.
This transport gate does not supply a trusted Runtime Authority adapter or enable
any currently refused execution command or SDK mutation phase.

### Automations event reads

`coven.automations.events.read.v1` accepts the global feed (`feed` with ID `all`) or a specific automation, occurrence or run. If the ID is unknown for the requested kind, the daemon returns `404 NOT_FOUND` without issuing or pruning checkpoints. A matching stream head or entity identifies a known stream even when no events remain. A checkpoint alone does not establish identity. A known stream with no matching events returns an empty page unless retention has passed the requested cursor, in which case the response is `410 CURSOR_EXPIRED`.

A successful page issues a 24-hour checkpoint and can prune up to 100 checkpoints that expired more than seven days ago. No other table changes. Subscriptions can still start before the first event.

### Automations doctor observations

`coven.automations.doctor.v1` is an owner-local diagnostic read. It returns a
`coven.automations.doctor.v1` report in `result` and does not publish an event,
issue a checkpoint, reserve an adoption key, migrate the store, or dispatch.
TCP requests receive `403 AUTHORITY_REQUIRED` before store access, including
requests with caller-supplied owner labels.

The daemon uses a dedicated existing-store read-only connection with zero busy
wait and cooperative SQLite work/elapsed budgets. Budget exhaustion returns
`400` with reason `Automation doctor read budget exceeded.` and no partial
result; other open/read/lock failures use `Automation doctor observation unavailable.`.
The read does not repair file permissions or alter caller connection handlers.
These budgets do not assert a hard OS/I/O deadline or a ratified SLO.

The report contains `schemaVersion`, `observedAt`, and exactly eleven
`observations`. Each observation has a closed `category`, numeric `facts`,
explicit `gaps`, and a fixed `nextStep` code. Facts are bounded safe integers;
private IDs, owner strings, prompts, paths, logs, and raw errors are omitted.
Missing scheduler pass data is omitted rather than reported as a zero-duration
pass. Category/fact/gap/next-step mismatches are invalid reports.

Receipt commitment inspection uses the existing committed-receipt validator in
the same bounded snapshot. Its optional `receipt_commitments_checked` and
`invalid_receipt_commitments` facts cover base receipt/event digests, indexes,
run/attempt identity and terminal correlation. Checked count must equal the
stored receipt count and stay within the 256-receipt cap; a nonzero invalid
count requires `receipt_commitments_inconsistent`. Missing prerequisites,
invalid key metadata and input/read limits have separate fixed gaps and omit
both facts. `receipt_authority_not_verified` preserves the provider/authorized
sidecar boundary. The read performs no authority verification or activation.
All involved lookups use the main schema; temporary shadows are excluded.
Identity comparisons exclude case variants and numeric-affinity aliases while
retaining indexed candidate lookups on the supported schema.
Receipt/event bodies are individually capped at 128 KiB and jointly at 1 MiB.
A temporary SQLite string/BLOB/record limit of at most 256 KiB is restored on
all return paths and never raises a stricter caller limit. Older reports with
`receipt_integrity_not_verified` remain incomplete and cannot claim these facts.

`leases_fences` also counts run stop fences by lease: `stop_fences`,
`active_stop_fences`, `expired_stop_fences` and `invalid_stop_fence_expiries`.
Only each fence's bounded text lease timestamp is read from the main table. A
missing table or lease column, or a view in the table's place, reports
`stop_fence_store_unavailable` after the occurrence lease gaps and omits all
four counts. Otherwise all four are required, and the three lease counts must
sum to a total within the safe-integer range. Owner cancellations still
`requested` or `stopping` are counted by their own lease the same way:
`pending_cancellations`, `active_pending_cancellations`,
`expired_pending_cancellations` and `invalid_pending_cancellation_expiries`,
with `cancellation_store_unavailable` as the last lease gap when the main
`automation_cancellations` table or its `state` or lease column cannot be read.

`queue` also counts runs that settlement has not finished: `running_runs`,
`running_runs_with_ended_sessions` (the session is `completed`, `failed`,
`cancelled`, `killed` or `idle`), `running_runs_with_failed_latest_attempt`
(no authority profile, and the latest attempt is `failed`; this is stored
state, not retry eligibility) and `running_runs_with_ambiguous_latest_attempt`
(the latest attempt is `ambiguous`). No subset may exceed the total, the
failed and ambiguous subsets are disjoint, and the failed-attempt subset may
not exceed `failed_attempts` in `repeated_failures` when both are present. A
missing table or required column among `automation_runs`, `sessions` and
`automation_attempts`, or a view in a table's place, reports
`running_run_store_unavailable` as the last queue gap and omits all four
counts. Otherwise all four are required.

This initial diagnostic contract explicitly reports incomplete evidence. It has
no aggregate health or certification bit. See the [doctor runbook](reference/automations-doctor.md)
for each category's scope and remaining checks. The complete doctor outcome in
#1355 and the full certification outcome in #858 remain open.

### Automations explanation

`coven.automations.explain.v1` (`{ "id": "<automation-id>" }`) is an
owner-local read that names what decides whether one routine runs next. Over
TCP it returns `403 AUTHORITY_REQUIRED` before store access. It returns
`{ "explanation": … }` as the response's event payload, as
`.definition.health.v1` and the occurrence and run reads do. Nothing is
published, and the read itself writes nothing; the route opens the store as
every owner-local action does. An unknown id or a mission returns
`404 NOT_FOUND`; a tombstoned routine returns `410 GONE_TOMBSTONED`.

The explanation carries `automationId`, `revision`, `lifecycleState`,
`observedAt`, a non-empty, ordered `conditions` list, and a `work` list with
`workTruncated`. `conditions` say whether planning creates the routine's next
occurrence; `work` says what holds the occurrences that already exist. Each
condition has a `code` and a `nextStep`, and some have `at` or
`failureClass`:

| `code` | Holds when | `nextStep` |
| --- | --- | --- |
| `not_active` | the stored `status` is not exactly `ACTIVE`, or the readable definition's own status is not `ACTIVE` | `activate_if_intended` |
| `quarantined` | retry exhaustion quarantined the routine; `at` is the quarantine time and `failureClass` its class, each omitted unless canonical | `review_failure_then_unquarantine` |
| `definition_unavailable` | the stored definition is unreadable or fails validation; or, with a stored `status` of `ACTIVE`, planning could not verify its revision: a missing or stale digest, a definition whose own `id` is not the routine's, or an unreadable creation or revision time | `revise_definition` |
| `schedule_history_unreadable` | with a stored `ACTIVE` row and a verified revision, the latest slot recorded for the current revision is unreadable, so planning fails the routine whenever it reads that history | `revise_definition`; a new revision starts an empty history |
| `next_slot` | none of the above holds; `at` is the schedule's first slot after `observedAt` | `none` |

These are the predicates planning applies, read from the main schema. Every
blocking condition that holds is listed in the order above, because each alone
keeps planning from scheduling the routine. The revision and history checks
apply only to a stored `ACTIVE` row, because planning reaches them only then.
An unreadable creation time does not fail planning, which falls back to the
pass instant and still reads the history, so an unreadable history is listed
beside it. `next_slot` appears only when none holds. It states what the
schedule produces next, not that a pass will plan or launch it: the
scheduler's liveness is outside this read, and a due slot that planning has
yet to create is listed in `work`. Prompts, quarantine
reasons, validation text and lease owners are never returned.

`work` lists what the scheduler's claim gate counts against the routine: its
claimed, running and recovery-required occurrences, and every running run keyed
to the routine whose occurrence is not one of those. It also lists what a
scheduler pass would claim from, given the store at `observedAt`: the eligible
queue and a due slot that planning has yet to create. Before claiming, a pass
settles retries and held failed attempts once their deadlines pass, settles
runs whose session has finished, stops runs whose session is still running past
their deadline or has not started when their claim's lease expires, finishes
cancellations left past their execution lease, defers to a stop fence on a run,
and returns or fails stale and expired claims (`retry_expired`, `retry_held`,
`session_finished`, `timeout_expired`, `launch_abandoned`,
`cancellation_expired`, `stop_fenced`, `claim_stale` and `lease_expired`,
below). Each releases the hold it lists, except where the
pass holds the run, as described below. A run the pass acts on without one of
these codes is listed as `in_flight` or `running_run`, and each code's section
below says when; a `running_run` item is never named further, as described
after them. It holds at most 20 items: those that
hold claims first, then by code in the order below, with each code that
replaces another item sorted as that item, then by stored scheduled time and
ids. `workTruncated` is `true` when more exist. All reads, `conditions`
included, come from one read transaction. Each item has a
`code`, `holdsClaims` and a `nextStep`, and `occurrenceId`, `runId` and `at`
(the occurrence's scheduled time, in canonical millisecond form) when each
exists and is readable. A retry item also carries `notBefore` and
`deadlineAt`, a `timeout_expired` item `deadlineAt`, and a claimed
occurrence's item `leaseExpiresAt`, described below. An id is omitted when it
is empty, longer than 512 bytes, not valid UTF-8, has leading or trailing
whitespace, or contains a control character. A stored time is omitted when it
is longer than 64 bytes or is not a readable timestamp.

| `code` | What it is | `holdsClaims` | `nextStep` |
| --- | --- | --- | --- |
| `in_flight` | a `claimed` or `running` occurrence, given as `state`; `runId` is its running run, the lowest id if several | always | `inspect_occurrence` |
| `claim_stale` | a claimed occurrence the daemon claimed under a generation of the scheduler authority other than the current one, or under none, with no run at all; it replaces the occurrence's `in_flight` item | until the next pass returns it to `planned` | `await_scheduler_pass` |
| `lease_expired` | a claimed occurrence whose lease has expired, claimed by the daemon under the current generation or manually with none, with no running run; it replaces the occurrence's `in_flight` item | until the next pass settles it `failed` | `await_settlement` |
| `running_run` | a running run keyed to the routine whose occurrence is not listed above: a retry on a still-planned occurrence, or a run whose occurrence is settled, another routine's, or missing | always | `inspect_run` |
| `retry_waiting` | such a run retrying a planned occurrence: it has no session and an adopted attempt whose `notBefore` is after `observedAt`, and its deadline has not passed | always | `await_retry` |
| `retry_expired` | a run with no session and an adopted attempt, retrying a planned occurrence or this routine's claimed one, whose deadline has passed; it replaces that run's `running_run` or `in_flight` item | until the next pass settles it | `await_settlement` |
| `retry_held` | a claimed or running occurrence whose run's latest attempt failed and is held for an operator retry, described below; it replaces the occurrence's `in_flight` item | until a pass settles it at the run's deadline | `await_settlement` |
| `session_finished` | a claimed or running occurrence whose run's session has finished, described below; it replaces the occurrence's `in_flight` item | until the next pass settles the run, unless settlement holds the run | `await_settlement`, or `await_runtime_authority` for a Runtime Authority run |
| `timeout_expired` | a claimed or running occurrence whose run's session is still running past the run's deadline, described below; it replaces the occurrence's `in_flight` item | until the next pass settles the run `failed`, unless it holds the run for recovery | `await_settlement`, or `await_runtime_authority` for a Runtime Authority run |
| `launch_abandoned` | a claimed occurrence whose run's session has not started when the claim's lease expires, described below; it replaces the occurrence's `in_flight` item | until the next pass settles the run `failed`, unless it holds the run for an operator retry or for recovery | `await_settlement`, or `await_runtime_authority` for a Runtime Authority run |
| `cancellation_expired` | a claimed or running occurrence whose run's cancellation was left `requested` or `stopping` past its execution lease, described below; it replaces the occurrence's `in_flight` item | until the next pass settles the run `cancelled`, unless it holds the run for recovery | `await_cancellation`, or `await_runtime_authority` for a Runtime Authority run |
| `stop_fenced` | a claimed or running occurrence whose run is under a stop fence no code above names, described below; it replaces the occurrence's `in_flight` item | until the stop holding the fence, or the pass that reaches it, settles the run or holds it for recovery | `await_cancellation` when the run's requested cancellation holds the fence; otherwise `await_settlement`, or `await_runtime_authority` for a Runtime Authority run, when a pass reaches the fence, and `inspect_run` when none does |
| `eligible_now` | a planned occurrence the scheduler's eligible queue selects now, unless misfire policy skips it first | never | `await_scheduler_pass` |
| `due_unplanned` | the slot the next pass plans for the routine, with no `occurrenceId`; `at` is the slot | never | `await_scheduler_pass` |
| `recovery_required` | a `recovery_required` occurrence; `runId` is its running run, if any | while a running run keyed to the routine is on it | the step recovery takes, below |

An `eligible_now` item is read with the scheduler's own eligibility statement,
for the routines a planning pass admits. Planning admits a routine it reaches
without failing: a stored `ACTIVE` row, not quarantined, whose readable
definition is `ACTIVE`, with a verified revision and a readable schedule
history. An unreadable creation time does not keep it out, so such an item can
appear beside `definition_unavailable`. A ready adopted retry is selected even
when planning does not admit the routine, unless the routine is quarantined.
Its occurrence is then listed twice, as `running_run` and as `eligible_now`.

A retry item says what the daemon does with the retry next. Each pass first
reconciles runs. A run with no session and an adopted attempt whose deadline
has passed is settled `failed`, with its `planned` or `claimed` occurrence,
whatever its `notBefore`, before anything is claimed. That releases its hold,
so the same pass can claim another occurrence of the routine. A
`retry_waiting` item's occurrence can be claimed again from `notBefore`,
subject to the rest of the claim gate: the occurrence's routine must not be
quarantined, and no other work may hold it. If the deadline comes first, the
retry is settled `failed` then instead. A pass runs about once a minute, so a
retry can start up to a minute after `notBefore`. Once `notBefore` has passed,
a retry the queue can claim is listed as `running_run` and `eligible_now`; one
it cannot claim stays `running_run` until its deadline.

Reconciliation parses the whole stored deadline, while the queue compares the
deadline and `not_before` as stored text. A retry is listed as waiting only
when its deadline is open both ways. `notBefore` is the latest adopted attempt
time still ahead, shown only when it is stored in canonical form, and
`deadlineAt` is the parsed deadline, truncated to the millisecond.

Some runs anywhere in the store fail reconciliation on every pass for every
routine. Until they are repaired, no claim is released and nothing is claimed.
Among them:

- any running run with a value settlement decodes as text, such as its
  deadline, its session's exit time or its latest attempt's settlement time,
  that is stored as anything but text or null, or is not valid UTF-8;
- a run whose text deadline cannot be parsed, when it is a retry with no session
  and an adopted attempt, has an attempt still live, or is an unfenced plain run
  holding a failed attempt or whose session has finished;
- a running run on an occurrence whose session is `created` or `orphaned`,
  when the session's creation time or the occurrence's kind or lease owner
  cannot be read, or the session id is not readable text or contains a NUL
  byte, on which restart containment fails;
- a `requested` or `stopping` cancellation of any run whose stored execution
  lease is not after `observedAt`, when one of its values is not readable text,
  its requester cannot be read, or its run has a deadline that cannot be read,
  on which cancellation reconciliation fails;
- a `stopping` cancellation of any run whose stored execution lease is not
  after `observedAt`, when the run's occurrence is planned, settled or missing,
  on which holding the run for recovery fails;
- a run holding its own expired timeout or recovery stop fence on its session
  with more than one live attempt there, where a dispatch needs none, or a
  plain run whose finished session's latest attempt is live on another
  session, once settlement, timeout enforcement or abandoned-launch recovery
  reaches it as described under `stop_fenced`, on which holding the run for
  recovery fails, where a requested cancellation's own fence counts once the
  run's deadline has passed and the cancellation is rejected;
- a retry with no session and an adopted attempt whose expired retry's
  occurrence is neither `planned` nor `claimed`, on which timeout enforcement
  fails before settlement runs;
- an unfenced run holding a failed attempt whose occurrence is not `claimed`,
  `running` or `recovery_required` at its deadline, on which settlement fails
  after timeout enforcement has run;
- a plain run whose session has finished, unfenced or with an ambiguous latest
  attempt, whose occurrence is planned or missing, or settled in a state other
  than the one that evidence gives, on which settlement fails, unless a plain
  failure before the run's deadline holds the run for an operator retry; a
  Runtime Authority run whose session has finished, and a plain run whose
  session has finished holding its own expired timeout or recovery stop fence
  with a live attempt, fail the same way when the occurrence is planned,
  settled or missing, on which holding the run for recovery fails.

Such a run is not named: it is listed as `running_run`, or its occurrence as
`in_flight` or `recovery_required`.

A `retry_held` item is a failed attempt held for an operator retry: its run
has no authority profile and its latest attempt failed. The run holds the
routine's claims until a pass settles it and its occurrence `failed`: the first
pass at or after the run's deadline, or the next pass if it has none. An
operator can open a retry first with `coven.automations.attempt.retry.v1`,
which `coven automations retry` sends. It refuses in several cases, among them
a run with no deadline or past it, and one with no attempt left. The retry
returns the occurrence to `planned`, and the run, still holding the claims, is
then listed as `running_run`, and as `eligible_now` while the queue can claim
it.

A held run with a stop fence, which settlement skips on every pass, is listed
as `stop_fenced`, below. These held runs are listed as `in_flight` instead:

- one with a stopping cancellation, whose reconciliation can fail the pass once
  it expires;
- one with an attempt still live, which timeout enforcement or abandoned-launch
  recovery can stop first;
- one sharing its occurrence with another running run, which can settle the
  occurrence first;
- one on a running occurrence whose run has no session, an adopted attempt and
  a deadline, on which timeout enforcement fails the pass.

A held run whose occurrence awaits recovery is listed as `recovery_required`;
unless one of the cases above applies, settlement settles both at the deadline.
One whose occurrence is not this routine's claimed or running one is listed as
`running_run`.

A `session_finished` item is a run whose session has finished: its status is
`completed`, `failed`, `cancelled`, `killed` or `idle`. The next pass settles
the run and its occurrence from the session's evidence; a run whose latest
attempt is ambiguous settles `failed`, at that attempt's settlement time. A
plain run whose latest attempt failed is a held retry instead, described above.
Two outcomes keep the routine's claims:

- a plain run that failed with no ambiguous stop, while its deadline is still
  ahead and its latest attempt is below the attempt limit, is held for an
  operator retry, and is then listed as `retry_held`;
- a Runtime Authority run is held for recovery, since no trusted adapter
  consumes its evidence yet, and its occurrence is then listed as
  `recovery_required` with next step `await_runtime_authority`.

A plain run with a stop fence is listed as `stop_fenced`, below, unless its
latest attempt is ambiguous: settlement settles that from the session's
evidence, fence or not. These runs with a finished session are listed as
`in_flight` instead:

- one with an expired cancellation, which reconciliation acts on first;
- one sharing its occurrence with another running run, which can settle the
  occurrence first;
- a plain run whose ambiguous attempt has a pending cancellation of its own,
  which settlement leaves to that cancellation;
- a plain run whose latest attempt is not live, ambiguous or failed, or a
  Runtime Authority run without exactly one unresolved attempt, on which
  settlement fails the pass;
- one with a value settlement cannot read where it reads it, such as a deadline,
  an exit time, an exit code or a plain run's pinned definition, on which
  settlement fails the pass.

A run with a finished session whose occurrence awaits recovery is listed as
`recovery_required`; the next pass can settle both, or hold the run as above.

A `timeout_expired` item is a run whose session is still `running` after the
run's deadline, given as `deadlineAt`. Timeout enforcement parses the whole
deadline, so a deadline with an offset counts from its own instant. The next
pass stops the session. A plain run whose stop is confirmed is settled `failed`
with its occurrence, and its attempt `timed_out`. When the stop is not
confirmed, its attempt is marked ambiguous and its occurrence is held for
recovery, and is then listed as `recovery_required`. A Runtime Authority run is
held for recovery either way.

These runs past their deadline are listed as `in_flight` instead:

- one whose session is `created` or `orphaned`, which restart containment can
  act on first, from containment receipts outside the store;
- one with no live attempt on the session, which the pass does not stop; an
  attempt still dispatching needs no session;
- one with more than one live attempt on the session, one whose session
  another running run shares, a plain run whose dispatching attempt would take
  a session another attempt holds, or a Runtime Authority run with another
  unresolved attempt, on which the stop can fail the pass;
- one with a requested or stopping cancellation, which the pass leaves to that
  cancellation, or reconciles first once it expires; an expired stopping one can
  be named `cancellation_expired` instead, below;
- one sharing its occurrence with another running run, which can settle the
  occurrence first;
- one with a value the pass cannot decode, such as its session's exit code or
  update time or a plain run's pinned definition, which can fail the pass.

One with a stop fence, which the pass leaves to that stop, holds for recovery
when its own timeout stop expired, or skips when that stop's expiry cannot be
read, is listed as `stop_fenced`, below. A run past its deadline whose
occurrence awaits recovery is listed as `recovery_required`; timeout
enforcement does not stop it.

A `launch_abandoned` item is a run whose session is still `created` when its
claim's lease, given as `leaseExpiresAt`, has expired: its launch never
started. Abandoned-launch recovery compares the lease and the run's deadline as
stored text, and leaves a run whose stored deadline is not after `observedAt`
to timeout enforcement. The next pass stops the launch. A plain run whose stop
is confirmed is then settled like one whose session has finished, from the
session's last exit time, or the time of the stop when it has none: its attempt
`failed`, or `timed_out` when that time is not before the parsed deadline, and
the run and its occurrence `failed`. A failed attempt can instead be held for
an operator retry, as described for `session_finished` above. When the stop is
not confirmed, its attempt is marked ambiguous and its occurrence is held for
recovery, and is then listed as `recovery_required`. A Runtime Authority run is
held for recovery either way. A pass that finds a containment receipt outside
the store proving the launch already stopped settles or holds it as when the
stop is confirmed.

These launches past their lease are listed as `in_flight` instead:

- one with no lease, or whose stored lease is after `observedAt`, which
  recovery does not stop yet;
- one whose stored deadline is not after `observedAt`, which recovery leaves to
  timeout enforcement;
- one with no live attempt on the session, which recovery does not stop; an
  attempt still dispatching needs no session;
- one with more than one live attempt on the session, or a Runtime Authority
  run with another unresolved attempt, on which the stop can fail the pass, or
  one whose session another running run shares, which the stop also ends;
- a plain run whose latest attempt is not live, which settlement settles
  without that attempt;
- one with a requested or stopping cancellation, which recovery leaves to that
  cancellation, or reconciles first once it expires;
- one sharing its occurrence with another running run, which can settle the
  occurrence first;
- one with a value the pass cannot read, such as its session's creation time
  or exit code, its occurrence's kind or lease owner, a plain run's deadline or
  pinned definition, or, for a plain run with a deadline, its session's exit
  time, which can fail the pass;
- one whose session id is longer than 200 bytes or holds anything but ASCII
  letters, digits, `-` and `_`, since restart containment reads a receipt file
  named by it, which can fail the pass.

One with a stop fence, which recovery leaves to that stop, holds the run for
recovery when it is the run's own expired recovery stop, or skips when that
stop's expiry cannot be read, is listed as `stop_fenced`, below. A launch past
its lease whose occurrence awaits recovery is listed as `recovery_required`;
abandoned-launch recovery does not stop it.

A `cancellation_expired` item is a run whose cancellation is still `requested`
or `stopping` when its execution lease has expired: the command that took it
stopped before finishing it. Reconciliation compares the lease as stored text.
It finishes the cancellation after restart containment, and before
abandoned-launch recovery, timeout enforcement and settlement. A requested
cancellation stops the session. When the stop is confirmed, a plain run is
settled `cancelled` with its attempt and occurrence, and a Runtime Authority run
is held for recovery. When it is not, the attempt is marked ambiguous and the
occurrence is held for recovery. A stopping cancellation never recorded its
stop's outcome, so the next pass marks the attempt ambiguous and holds the
occurrence for recovery, whatever the runtime. An occurrence held for recovery
is then listed as `recovery_required`.

These runs with an expired cancellation are listed as `in_flight` instead:

- one whose session is not `running`: restart containment can act on a
  `created` or `orphaned` one first, from containment receipts outside the
  store, and a finished one is settled from its own evidence;
- one whose requested cancellation's run has a parsed deadline not after
  `observedAt`, which reconciliation rejects before timeout enforcement stops
  the run, or a stored deadline not after it, which the stop compares as text
  and does not claim;
- one whose cancellation targets another session, or an attempt other than
  the run's only one live on its session, where a dispatch needs none, on which
  a requested cancellation's stop does nothing or can fail the pass;
- a Runtime Authority run with another unresolved attempt, on which that stop
  can fail the pass;
- a plain run whose requested cancellation targets a dispatch while another
  attempt holds the run's session: settling a confirmed stop binds the dispatch
  to that session, which fails the pass;
- one whose session another running run shares, which that stop also ends;
- one whose request already has a stored answer, which reconciliation replays
  without acting;
- one sharing its occurrence with another running run, which can settle the
  occurrence first;
- one with a value the pass cannot read, such as the cancellation's own values
  or requester, the run's deadline or a plain run's pinned definition, which
  can fail the pass.

One whose requested cancellation's run has a stop fence, which reconciliation
leaves to that stop, carries on with when it is the cancellation's own, or
holds the run for recovery when that has expired, is listed as `stop_fenced`,
below. A stopping cancellation stops no session and binds no dispatch, but
explain still lists it as `in_flight` under the conditions above on its session
and attempt, a Runtime Authority run's other attempts, and a shared session. A
passed deadline or a stop fence on its run does not keep it from being named.

A run with an expired cancellation whose occurrence awaits recovery is listed
as `recovery_required`, with next step `await_cancellation`, or
`await_runtime_authority` for a Runtime Authority run.

A `stop_fenced` item is a run under a stop fence: the row a stop takes on the
run before it kills the session, naming the session, the stop's owner
(`timeout`, `recovery` or `cancellation`), its operation key and when it
expires. A stop in progress holds a live fence; one that stopped before
finishing leaves an expired one. Settlement and every stop defer to the fence,
except settlement of a run whose latest attempt is ambiguous, which settles the
stop whose outcome was unknown from the session's evidence, fence or not, and
is listed as `session_finished`. The item's next step says what ends the
fence:

- `await_cancellation`: the run's requested cancellation holds the fence, on
  the run's session under its own key. Its command finishes it, or its
  reconciliation once its lease has expired, which carries on with the stop
  while the fence is live and holds the run for recovery once it has expired.
  Once the run's deadline has passed, reconciliation rejects the cancellation
  and releases its fence instead, and the pass then stops or settles the run as
  if it were never fenced, with the next step below.
- `await_settlement`, or `await_runtime_authority` for a Runtime Authority run:
  the run's own timeout or recovery stop left the fence on its session, and a
  pass reaches it with exactly one live attempt there, where a dispatch needs
  none: settlement, once a plain run's session has finished with the latest
  attempt live; timeout enforcement, at the deadline of a dated run whose
  session has not finished, from a timeout stop; abandoned-launch recovery, at
  the lease end of a claim whose session is still `created` and whose stored
  deadline has not passed, from a recovery stop. That pass skips the run while
  the fence is live, and holds it for recovery once it has expired: its attempt
  is marked ambiguous and its occurrence is then listed as `recovery_required`.
  Settlement of a plain run whose finished session sits behind its own expired
  timeout fence is the exception wherever holding it would succeed and its
  deadline can be read: the fence is taken only after the deadline, so the pass
  settles the attempt `timed_out` and the run and occurrence `failed` by the
  deadline rule, and releases the fence (#1489).
- `inspect_run`: no pass ends the fence. It is on another session, left by
  another stop than the one that reaches the run, held under another key than
  the run's requested cancellation, or on a run no pass reaches: one with no
  deadline whose session has not finished, one with no live attempt on the
  session, or a launch whose stored deadline has passed, which recovery leaves
  to timeout enforcement. The same holds when the expiry cannot be read, which
  makes each stop and settlement skip the run (#1514). `coven automations
  leases` counts the fence.

These runs under a stop fence are listed as `in_flight` instead:

- one with more than one live attempt on its session, or a plain run whose
  finished session's latest attempt is live on another session, on which
  holding it for recovery fails the pass once its own fence has expired;
- one whose fence a stopping cancellation holds, which that cancellation's
  reconciliation ends, as described under `cancellation_expired`;
- a Runtime Authority run whose session has finished, which settlement handles
  as described under `session_finished`, fence or not;
- one with a value the pass cannot read before the fence matters: a value
  settlement's scan decodes, the deadline of a run whose session has not
  finished, an expired cancellation's own values, or, for a session still
  `created` or `orphaned`, what restart containment reads, which can fail the
  pass.

A run under a stop fence whose occurrence awaits recovery is listed as
`recovery_required`.

A `running_run` item is a running run keyed to the routine whose occurrence is
not one of the routine's claimed, running or recovery-required ones: a planned
or settled one of its own, another routine's, or none. Only a retry on a
planned occurrence, of any routine, is named instead, as `retry_waiting` or
`retry_expired` above. Every other such run stays `running_run` whatever the
next pass does with it, and `coven automations run <id>` shows why it is there.
The pass treats it as it treats any run on that occurrence:

- one on another routine's claimed, running or recovery-required occurrence is
  stopped, settled, held or left as the sections above describe for a run on
  such an occurrence, and that routine's explanation names it under the
  occurrence;
- one whose occurrence is already settled is settled alone, releasing its
  hold, when its finished session gives the occurrence's own state:
  `succeeded` for a completed session with exit code 0 that ended before the
  run's deadline, `cancelled` for a cancelled session that did, and `failed`
  otherwise, or for an ambiguous attempt. A plain failure before the run's
  deadline is held for an operator retry instead, as for `session_finished`.
  Timeout enforcement, abandoned-launch recovery and a stop fence that has not
  expired leave such a run alone, as they do one on a planned or missing
  occurrence;
- a requested cancellation of one whose occurrence is not claimed or running
  is left `requested` while the run's deadline is ahead: each pass takes the
  cancellation's lease and refuses the stop, whose fence needs such an
  occurrence. Once the deadline has passed, the pass rejects the cancellation,
  as it does for any run that reached its timeout first, and leaves the run.

Where settlement, timeout enforcement's retry settlement or the cancellation
reconciler reaches such a run otherwise, it fails every pass, as the store-wide
list above says.

Claim releases describe the next pass of the daemon holding the scheduler
authority on record, if that pass completes. It first returns to `planned`
every claim the daemon made under a generation other than the current one, or
under none, that has no run, and after planning settles `failed` every expired
lease of a daemon claim of the current generation, or of a manual claim with no
generation, that has no running run; both happen before anything is claimed. A
pass that fails part way, as above or because planning fails, releases only
what it reached. A released claim no longer holds the routine's claims, so the
same pass can claim another occurrence of the routine, which is not listed
while the claim holds; a returned claim can itself be claimed again or
superseded. When no daemon holds the authority, no claim is named released. A
daemon that takes over starts a new generation and runs its own startup
recovery first, so if the holder on record has stopped, these codes do not
describe what its successor does. The pass compares the lease as stored
text, so `leaseExpiresAt` is shown only when it is stored in canonical form.

A `due_unplanned` item is the slot planning creates when it next reaches an
admitted routine: the schedule's latest slot at or before `observedAt` and after
planning's cursor, the latest of the creation time, the revision time and the
latest slot recorded for the revision. Misfire policy then skips every planned,
due occurrence of the routine that has no running run and is earlier than the
routine's latest planned, due one. Neither an `eligible_now` item nor the
`due_unplanned` slot is listed when that would skip it. Planning creates the
slot under an id derived from it: when that id already exists, the slot counts
as planned and is not listed, and when another occurrence holds the routine's
slot, planning fails the routine and nothing of it is listed as claimable.

A pass reaches a routine when its planning page includes it: each pass plans at
most 64 routines, in name order, wrapping. It skips at most 64 occurrences, and
claims at most 64, from the routines on its page and from ready retries. One
unreadable time in any routine's eligible queue fails the whole pass;
`coven automations doctor` reports it. `coven automations status` reports the
scheduler's last pass.

A `recovery_required` item's `nextStep` is the step
`coven.automations.occurrence.recover.v1` takes, checked in recovery's order
against the occurrence's running runs:

1. `await_runtime_authority` when one is a Runtime Authority run. Recovery
   refuses it with `AUTHORITY_REQUIRED` until an adapter can produce
   authority-evidenced receipts.
2. `await_cancellation` while a cancellation of one is `requested` or
   `stopping`. Recovery refuses with `CANCEL_PENDING`.
3. `cancel_run` while one's latest attempt may still be live: `dispatching`,
   `started` or `observing`, or its session `created` or `running`. Recovery
   refuses with `ILLEGAL_TRANSITION` until the run is cancelled.
4. `recover_occurrence` otherwise.

`holdsClaims` mirrors the claim gate: while an item holds claims, the scheduler
claims no other occurrence of the routine. A `running_run` item's own
occurrence can still be claimed, as a ready retry's is. Because items that hold
claims come first, the first item answers whether any does, even when the list
is truncated. An adopted retry that is waiting for its next attempt, or is past
its deadline, also keeps its own occurrence from being claimed; its run is
listed as `retry_waiting` or `retry_expired`, or as `running_run` when its
times cannot be read as both reconciliation and the queue read them.
`work` is read whatever `conditions` say, so a paused or quarantined routine
still shows its work. Leases are read with
`coven.automations.occurrence.leases.v1` and runs with
`coven.automations.run.get.v1`.

### Automations schedule preview

`coven.automations.schedule.preview.v1` is an owner-local read of the slots
planning would consider inside a window, for one routine or for every routine.
Over TCP it returns `403 AUTHORITY_REQUIRED` before store access. Its answer is
`{ "preview": … }` as the response's event payload. It is read from one
snapshot, and nothing is published or written.

```json
{
  "action": "coven.automations.schedule.preview.v1",
  "from": "2027-01-04T00:00:00Z",
  "to": "2027-01-11T00:00:00Z",
  "id": "daily-report",
  "observedAt": "2027-01-04T00:00:00Z",
  "limit": 100
}
```

`from` and `to` are required RFC 3339 times; a slot is listed when
`from <= slot < to`. `to` must be after `from` and at most 15 days later, the
planner's search window. `id` is optional; without it every routine that is
neither tombstoned nor a mission is previewed. `limit` is optional, `1` to
`500`, default `100`, and counts rows. `observedAt` is optional and defaults to
the daemon's clock. A value earlier than the daemon's clock is refused, because
the stored fences describe the present. Any other field, a malformed time, a
reversed or longer window, a limit outside the range and a malformed `id` each
return `400 VALIDATION_FAILED`. An unknown id or a mission returns
`404 NOT_FOUND`; a tombstoned routine returns `410 GONE_TOMBSTONED`.

The preview models one planning pass at `observedAt`, no pass between the
daemon's clock and `observedAt`, and a pass at every slot after `observedAt`.
With `observedAt` at `from` it lists what planning creates when every slot's
pass runs. With `observedAt` at `to` it lists what one late pass creates.
Planning plans only the latest slot due at a pass, from the cursor its
revision keeps, and fences a slot by the id `<automationId>-<slotMillis>`; the
preview reads the same cursor and fences with the planner's own functions.

The answer carries `observedAt`, `from`, `to`, the `rows` and `truncated`,
which is `true` when more rows exist than `limit`. Rows are ordered by
`automationId`, then `slot`. Each row has `automationId`, `revision` and a
`disposition`. A row that describes a slot also has `slot`, in canonical
millisecond form, and `localSlot`, the same instant in the routine's timezone
with its offset. An `already_planned` row also has `occurrenceId` and the
`occurrenceRevision` that planned it.

| `disposition` | Holds when |
| --- | --- |
| `would_plan` | the slot is after the planning cursor, no occurrence holds its fence id, and it is after `observedAt` or is the latest slot due at `observedAt` |
| `already_planned` | an occurrence already holds the slot's fence id, whatever revision planned it; planning creates nothing for the slot |
| `misfire_latest_only` | the slot is due at or before `observedAt` and after the cursor, but a later slot is due too, so misfire-latest collapses it |
| `skipped_not_active` | one row, no slot: the stored status, or the definition's own status, is not `ACTIVE` |
| `skipped_quarantined` | one row, no slot: retry exhaustion quarantined the routine |
| `skipped_definition_unavailable` | one row, no slot: the definition is unreadable or invalid, or planning cannot verify its revision, creation time or schedule history (`definition_unavailable` and `schedule_history_unreadable` in the explanation) |
| `skipped_not_scheduled` | one row, no slot: the routine declares a Psyche action, which planning does not schedule |

The skip rows follow planning's own order: stored status, quarantine, the
definition, its own status and action, then its revision and history. A slot
at or before the cursor that no occurrence fences is not listed, because no
pass considers it again. The preview says nothing about overlap, admission or
runtime availability when a slot arrives, nor whether claiming later skips an
older planned misfire. Prompts, digests, adoption keys, lease owners and failure
text are never returned.

Other unknown action ids return `400` and fail closed:

```json
{
  "ok": false,
  "accepted": false,
  "action": "desktop.deleteEverything",
  "status": "rejected",
  "reason": "unknown action `desktop.deleteEverything`"
}
```

### Automations reconcile preview

`coven.automations.run.reconcile.preview.v1` (`{ "runId": "<run-id>" }`) is an owner-local read. It reports what `coven.automations.occurrence.recover.v1` would decide now for one run, and which stored evidence that decision rests on, without deciding (#1909). Over TCP it returns `403 AUTHORITY_REQUIRED` before store access. A request with any field other than `action`, `runId`, `origin` and `intentId`, or a `runId` that is empty, longer than 512 bytes, has leading or trailing whitespace or contains a control character, returns `400 VALIDATION_FAILED`. An unknown run returns `404 NOT_FOUND`, and a store that cannot be read returns `500 INTERNAL` with a fixed message. The answer is the response's event payload `{ "reconcile": … }`. Nothing is published. The preview reads the run's authority profile, any trusted terminal-observer keys it needs, and the evidence and recovery rows in one deferred transaction. It rolls back the transaction without writing anything.

| Field | Meaning |
| --- | --- |
| `runId`, `occurrenceId`, `automationId` | the run, its occurrence (or `null`), and its routine |
| `observedAt` | the daemon clock in canonical millisecond form, used to check the run deadline and stop-fence expiry |
| `runStatus`, `occurrenceState` | the stored run status and occurrence state |
| `attempt` | the latest attempt's `number` and `state`, or `null` |
| `sessionStatus` | that attempt's session status, or `null` |
| `held` | `true` when the run is `running` and its occurrence is `recovery_required` |
| `externalEffect` | `"undetermined"` when held, otherwise `null` |
| `findings` | why a held run is held, in the order below; empty when not held |
| `determinations` | for each determination, in order `failed_deterministic`, `retry_with_new_attempt`: `{ determination, accepted: true, resultingState }` or `{ determination, accepted: false, refusalCode }` |

`determinations` come from recovery's own decision. For the same snapshot and observation time, the command and preview use the same decision function. An accepted determination leaves `resultingState` (`failed` or `planned`), and a refused one carries the error code the command would return. A later command can see newer evidence. A run whose occurrence the command would act on through another running run, and a run without an occurrence, have an empty list.

The daemon derives `findings` from structured rows and omits the hold's free-text reason.

| Finding | Holds when |
| --- | --- |
| `authority_bound` | the run has a Runtime Authority profile; recovery refuses it with `AUTHORITY_REQUIRED` |
| `terminal_evidence_missing`, `terminal_evidence_unverifiable`, `terminal_evidence_partial`, `terminal_evidence_unknown`, `terminal_evidence_policy_violating`, `scoped_read_withheld`, `scoped_read_unreconciled`, `terminal_evidence_complete` | after `authority_bound`, the verdict settlement reaches on the run's stored terminal evidence, verified with the store's trusted terminal-observer keys. `terminal_evidence_complete` is complete evidence that arrived after the hold, which settlement leaves to the owner |
| `cancel_pending` | a cancellation of the run is `requested` or `stopping` |
| `restart_reconciliation_pending` | a plain run's latest attempt is still `dispatching`, `started` or `observing` with no stop fence: the shape a daemon shutdown leaves. Recovery refuses both determinations until startup reconciliation moves the attempt |
| `attempt_ambiguous` | the latest attempt is `ambiguous` |
| `session_live`, `session_orphaned` | the attempt's session is `created` or `running`; or `orphaned` |
| `attempts_exhausted` | the latest attempt is the tenth, the attempts table's bound |
| `stop_fence_live`, `stop_fence_expired` | a stop fence still owns the run, before or after its execution lease |
| `deadline_passed` | the run's deadline is at or before `observedAt` |
| `routine_not_active` | the routine is not `active`, or is tombstoned |

Stored rows record what the daemon observed, never what the ambiguous work did outside it, so a held run's `externalEffect` is always `undetermined`. The preview never recommends a determination. The output carries ids, states and enumerated codes only: no session ids, adoption keys, lease owners, failure text, statements or report content.

## Claude scoped writes v1

`capabilities.sessionClaudeWriteScope === true` advertises owner-local acceptance of `writeScope` on normal and adopted session launches. TCP rejects the field with `403 forbidden`. It is separate from unrestricted Full and the Codex-only `launchPolicy`; neither existing contract changes. Capability discovery does not establish platform/runtime qualification or grant authority.

For Claude `launchMode: "stream"`, `writeScope` is a closed object: `{ version: 2, primaryRoot: string, writableRoots: string[], readOnlyRoots: string[], protectedRoots: string[], mcpConfigFile?: string, mcpServerNames?: string[] }`. `mcpConfigFile` and `mcpServerNames` must be supplied together; the file is passed by absolute path because it can hold server credentials. Roots must be existing absolute directories and are canonicalized and deduplicated. `primaryRoot` must equal launch cwd and be explicitly writable. Protected roots cannot contain writable roots. A writable child outside any broader write grant may sit under a read-only parent; a read-only subtree inside a broader writable root cannot also contain a writable descendant. Unsupported overlaps and native rule syntax, including literal backslashes, are refused. Read-only and protected roots receive explicit Read rules and no write-directory grant; protected/nested read-only paths receive Edit denials.

The local CLI equivalent is `coven run claude --cwd /repo --stream-json --write-scope /private/path/scope.json -- "prompt"`. The JSON file is bounded to 65536 bytes. Do not combine this self-contained scope with `--permission`, `--add-dir`, or API `launchPolicy`. The caller supplies an authorized write set; prompts and model reports cannot confer access. Cave derives this set from live grants and retains read-only resource roots even beneath writable projects.

The execution profile is macOS with Claude Code 2.1.318 or later. Native settings files are not loaded, so the scope is the only permission source, apart from the owner-only `$COVEN_HOME/claude-owner-grants.json`, which can only add sandbox write paths, sandbox read paths, macOS service lookups and excluded commands (see `docs/CLAUDE-PERMISSIONS.md`). Both direct streaming and daemon builders check the selected runtime and audit protected and nested read-only filesystem objects. Bash is allowed without a per-command list because every command runs in Claude's OS sandbox, whose writable paths are the scope's writable roots; the launch fails if the sandbox cannot start, and a command cannot ask to leave it. That sandbox also refuses new hardlinks to objects outside the writable roots. Only servers named in `mcpServerNames` start, and their tools run outside the sandbox. A file under a protected root or a read-only root nested inside a writable root may have several hardlink names only when every name lies inside those audited trees and its metadata is unchanged when rechecked; any other name, including a writable or ungranted one, is refused. Directories are counted once by device and inode, so alternate spellings of one directory (such as macOS firmlinks) cannot vote twice. An audit of those trees exceeding 2000000 entries is refused. The audit is a snapshot check, not an atomic filesystem transaction. Writable project trees are not walked: they can hold millions of entries and package-store hardlinks (for example pnpm `node_modules`), so a pre-existing alias between a writable name and an ungranted object remains writable, as it was under unrestricted Full. Native `CLAUDE_` permission/settings/add-directory environment overrides and background session kinds are refused rather than silently dropping a possible administrator restriction. Provider credential and endpoint variables remain available. User/project settings sources and MCP configuration cannot broaden the requested scope.

Shell reads are limited under the user's home folder (#2311). The sandbox denies the home folder and re-opens the writable, read-only and protected roots, the owner's `allowRead` and `allowWrite` paths, Claude's own shell snapshot folders and a fixed list of tool paths (`TOOL_PATHS` in `claude_read_scope.rs`). A tool path that is missing or reached through a link is not opened. A linked git worktree beside a granted repository is a separate folder and needs its own grant, and a granted worktree also needs its repository granted for git to work. The launch is refused when the home folder cannot be resolved or named in a sandbox rule. No scope field changes: the read limit is derived from the roots a caller already sends.

This confines shell and file-tool writes, and shell reads under the home folder. File-tool reads outside the scope are refused because no rule allows them and a headless launch has nobody to approve them. It does not confine shell reads outside the home folder (such as `/private/tmp` and `/Volumes`), network access, listed MCP servers, the per-user temporary directory, or concurrent external filesystem actors. Same-user executable selection remains trusted. Other platforms/versions and unsupported layouts fail closed; no fallback to Full occurs. Permission-denial records and policy refusals must remain errors even if a later wrapper reports success. Scope admission, actual tool artifacts, provider-backed behavior, and release readiness require separate evidence.

## `POST /api/v1/sessions`

Any top-level `sessionPolicy` member, including `null`, returns
`400 invalid_request` before familiar lookup, store creation, or launch. Restricted
requests must use `POST /api/v1/sessions/restricted`; clients must not retry them
on this legacy endpoint. Apart from this downgrade guard, legacy launch parsing,
unknown-field handling, defaults, and behavior remain unchanged.

Launches a daemon-managed harness session. `model` is optional; when present,
the daemon forwards the provider-qualified id through the selected harness
adapter's declared `strip_provider` or `preserve` transform. Clients that omit
it retain the harness's own default model.

Clients must observe `capabilities.sessionLaunchPolicy === true` before sending
`launchPolicy`. The only supported policy is an exact, explicit Codex
`nonInteractive` contract: approval `never`, sandbox `workspace-write`, and
optional absolute additional directories. Every `addDirs` entry must be a
non-empty, existing directory; entries are canonicalized and deduplicated
before they reach Codex. This supports an explicitly granted mission workspace
outside the research context root without granting any implicit parent or
sibling path. Unknown fields or values, other harnesses or modes, relative,
missing, or non-directory paths fail with `400 invalid_request` before a
session row or process is created. Omitting `launchPolicy` preserves the
harness default.
This policy is owner-local-IPC-only: health advertises
`sessionLaunchPolicy: false` over TCP, and a TCP request that nevertheless
includes the field fails with `403 forbidden` before a session row or process
is created. Host and Origin allowlists do not grant this authority.
Capabilities advertise availability; the owner-gated local IPC boundary,
exact requested write set, and Rust validation remain the authority boundary.

```json
{
  "projectRoot": "/repo",
  "harness": "codex",
  "model": "openai/gpt-5.6-sol",
  "launchMode": "nonInteractive",
  "launchPolicy": {
    "approval": "never",
    "sandbox": "workspace-write",
    "addDirs": []
  },
  "prompt": "Fix the tests"
}
```

An unbound launch that omits `executionBinding` behaves as before. A bound
launch is no longer accepted on this legacy route: it must use
`POST /api/v1/adopted-sessions` with both `executionBinding` and
`requestAdoption`. After binding shape/relationship validation, omitting
`requestAdoption` here returns `request_adoption_required`; supplying it at
this forbidden legacy location returns `request_adoption_invalid` at
`requestAdoption`. See
[Psyche execution binding contract (`v1`)](#psyche-execution-binding-contract-v1)
and [Psyche request-adoption contract (`v1`)](#psyche-request-adoption-contract-v1).

### Ordinary-chat context intent (not enabled)

An explicit `contextAdmission` member must not silently become an ordinary
launch or input. The source-level
[`coven.chat_context_admission.v1` intent boundary](architecture/ordinary-chat-context-admission-v1.md)
validates a closed manifest and refuses execution while trusted Familiar
embodiment verification and native context-profile qualification are absent.
It issues no accepted receipt and advertises no new capability.

This is separate from `executionBinding` and `requestAdoption`. A caller must
not remove a rejected `contextAdmission` member and retry as a legacy launch.
Requests without the member retain their existing behavior.
Only owner-local `POST /sessions` and `POST /sessions/:id/input` interpret the
intent. Other mutations, including `/cast` and `/actions`, reject its presence
rather than dispatching an unbound session. No successful admission profile
is enabled; valid unverified requests receive `503` with `accepted: false` and
`receiptIssued: false`.

## Session-policy admission (`coven.session-policy.v1`)

The canonical cross-client contract and deterministic JSON fixtures live at
[`spec/coven-session-policy/v1/README.md`](../spec/coven-session-policy/v1/README.md).
This initial version is **refusal-only**: no verified positive enforcement backend
exists. No supported profile, accepted response, session ID, receipt, effective
grant, or new harness adapter is supplied by this contract.

Response bodies from these two session-policy endpoints are limited to **16,384
UTF-8 bytes**, including whitespace, for discovery, refusal, and structured
errors of any HTTP status. Consumers enforce the limit while reading, before
JSON parsing, and reject oversized or invalid-UTF-8 bodies without truncating,
assuming `not_started`, or retrying/falling back. The closed discovery/refusal
shapes are intrinsically small; this does not alter the existing health response
contract or turn its capability advertisement into an enforcement grant.

`GET /api/v1/session-policy` is inert on both owner-local IPC and TCP: it does not
open a store, resolve a familiar or path, inspect runtime state, or launch anything.
It returns:

```json
{"contract":"coven.session-policy.v1","enforcement":"unavailable","supportedProfiles":[],"reason":"no_verified_enforcement_backend"}
```

`POST /api/v1/sessions/restricted` requires owner-local IPC independently of its
body. TCP returns `403 forbidden` before the body is read. The owner-local boundary
accepts at most 1,048,576 raw UTF-8 bytes and validates a closed typed JSON object:

```json
{
  "contract": "coven.session-policy.v1",
  "requestId": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
  "invocationId": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
  "profile": "workspace-readonly-no-network.v1",
  "expiresAtUnixMs": 1800000000000,
  "launch": {
    "projectRoot": "/example/project",
    "cwd": "/example/project",
    "harness": "codex",
    "familiarId": "sage",
    "launchMode": "nonInteractive",
    "prompt": "Review the supplied material.",
    "title": "Wand review"
  }
}
```

All fields are required and nonnull; both objects reject unknown and duplicate
members, arrays in place of objects, wrong types, invalid Unicode, and NUL-bearing
strings. The IDs must be lowercase canonical hyphenated UUIDs. The only known
profile is `workspace-readonly-no-network.v1`, which requests project-root-confined
reads, no filesystem writes, no subsequent child processes, and no network,
including provider traffic. Knowing the profile does not imply support.

`expiresAtUnixMs` must be an integer in the JavaScript safe-integer range, strictly
after server admission time and no more than 300,000 ms later. This is an admission
deadline, not a process lease. Strings are bounded in UTF-8 bytes: paths 4,096 each,
harness/familiar IDs 128 each, prompt 1,000,000, title 512. Only title may be empty;
familiar IDs cannot have surrounding whitespace. `launchMode` is exactly
`nonInteractive`. Bundled harness IDs are `codex`, `claude`, `coven-code`, and
`copilot`; configured external adapters are not inspected. The closed schema
intrinsically keeps valid JSON depth below 16. Paths remain opaque and are not
resolved or granted at this refusal boundary.

Unknown contract/profile/harness, malformed fields, excessive body/string size,
and excessively future deadlines return structured `400 invalid_request`.
Elapsed deadlines return structured `409 session_policy_expired`. Complete field
validation precedes deadline evaluation. None of these paths accesses the store,
familiar resolver, or runtime.

A valid current request returns HTTP **409**, with exactly:

```json
{"contract":"coven.session-policy.v1","requestId":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","invocationId":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb","requestDigest":"sha256:c61bac56f84d1f3fddd5e70da35a7e8906f9bd4bac769b5d4ad61769dae83fdb","decision":"rejected","code":"enforcement_unavailable","admission":"not_started"}
```

That digest binds the **exact transmitted bytes** of the compact shared
`fixtures/request.json`, including its trailing LF, at the fixture's injected
admission time `1799999700000`; it does not hash the indented example above.
Whitespace or Unicode encoding changes intentionally change the digest. Freeze
and send the same bytes once; do not canonicalize or reserialize them for binding.
The echoed IDs and SHA-256 correlate a refusal, not a signature, authentication,
grant, or proof that any other process is stopped.

Only this well-formed correlated refusal asserts `not_started`. Clients must not
derive that state from generic errors, timeouts, cancellation, malformed responses,
or disconnection, and must not retry/fall back to legacy launch automatically.
An accepted response is invalid under this version. Positive backend support and
its accepted-response/lifecycle contract require separate review and a newly
negotiated revision; existing Codex workspace-write flags and automation authority
do not satisfy this profile.

## Dispatched sessions (`POST /api/v1/dispatched-sessions`)

A dispatch is one familiar asking the daemon to launch another in a project
root. The daemon enforces the requested permission itself and holds the
canonical project root for the launched session.

Clients must observe `capabilities.sessionDispatch === true` first. The route is
owner-local IPC only: TCP returns `403 forbidden` before the body is read, and
Host and Origin allowlists do not grant it. The daemon authenticates the
transport. It does not decide who may dispatch whom: `callerFamiliarId` is
attribution, not delegation authority, and that decision stays with the client.

The body is a closed object of at most 1,048,576 bytes. Unknown, duplicate and
missing members, and an array in place of the object, return
`400 invalid_request` before anything is reserved or started.

```json
{
  "requestId": "1f0c2a9e5b7d4c3e8a6f0b1d2c3e4f5a",
  "callerFamiliarId": "nova",
  "familiarId": "cody",
  "projectRoot": "/repo",
  "permission": "read-only",
  "harness": "codex",
  "launchMode": "nonInteractive",
  "prompt": "Review the change.",
  "model": "openai/gpt-5.6-sol",
  "title": "Review"
}
```

| Member | Required | Rule |
| --- | --- | --- |
| `requestId` | Yes | 1 to 128 characters of `a-z`, `0-9` or `-`. The idempotency key. |
| `callerFamiliarId`, `familiarId` | Yes | Ids in the daemon roster, without surrounding whitespace. They must differ. |
| `projectRoot` | Yes | An absolute path to an existing directory, at most 4,096 bytes. The daemon canonicalizes it and launches there. |
| `permission` | Yes | `full` or `read-only`. There is no default. |
| `harness` | Yes | A configured harness id. |
| `launchMode` | Yes | `interactive`, `nonInteractive` or `stream`. |
| `prompt` | Yes | Non-empty, at most 1,000,000 bytes. |
| `model` | No | A provider-qualified id, forwarded as on an ordinary launch. |
| `title` | No | Non-blank, at most 512 bytes. Defaults to the prompt. |

`launchPolicy`, `writeScope`, `executionBinding`, `requestAdoption`,
`sessionPolicy` and `cwd` are not members of this body.

### Permission

The daemon builds the harness's sandbox arguments from the adapter's declared
mapping. Nothing in the request reaches them, and the
`COVEN_CLAUDE_BYPASS_PERMISSIONS` opt-in adds no second permission flag to a
dispatched launch. A mode is supported only for an adapter that declares a
mapping for it: the bundled `codex`, `claude`, `coven-code` and `copilot` do.

`read-only` is refused for `launchMode: "interactive"`. An interactive
session's own input can leave the harness's read-only mode (approve a plan,
switch modes, grant an escalation), so the daemon could not hold it there.
`nonInteractive` and `stream` launches take `read-only`; `full` takes any mode.

An unknown mode, a harness that cannot apply it, or a launch mode it cannot be
held in returns `400 dispatch_permission_unsupported` with `details.harness`,
`details.permission` and `details.launchMode`. The launch is never run
unrestricted instead.

`read-only` is the harness's own read-only mode, the same one
`coven run --permission read-only` selects (Claude plan mode, the Codex
read-only sandbox). It is not the `workspace-readonly-no-network.v1` profile and
it is not OS-verified containment. On Claude it also denies file edits and MCP
tools, but the shell stays available, and a shell command can write files.

### Root reservation

Two roots conflict when they are the same directory or one contains the other.
Canonical paths are compared first. Directory identity (device and inode on
Unix, volume serial and file id on Windows) then catches a second spelling of
the same directory or of a containing one. A session whose root was stored as
it was given, as external registration does, is resolved before it is compared,
so a link into or above a root counts. A reservation also records its root's
identity, so a held directory that is renamed is still held. Sibling
directories do not conflict, including sibling git worktrees of one checkout.

A dispatch is refused with `409 project_root_reserved` when its root conflicts
with:

- a dispatched session that is `created`, `running` or `orphaned` and has not
  been released, or
- any other session that is `created` or `running`, including an external
  session registered as running.

`details.sessionId` names the holder, and `details.requestId` is present when
the holder was dispatched. An `orphaned` session that was not dispatched does not
hold a root: the daemon lost that process at a restart and nothing settles the
row afterwards.

The conflict check, the reservation and the session row commit in one SQLite
`IMMEDIATE` transaction, so of several concurrent dispatches into one root
exactly one is admitted. A reservation is active exactly while its session is:
exit, kill and a failed start release the root through the session's status,
with no separate release step.

While a dispatch holds a root, every other way of starting a session there is
refused. `POST /api/v1/sessions`, `POST /api/v1/adopted-sessions`,
`POST /api/v1/sessions/external` and `POST /api/v1/main-session/turn` return
`409 project_root_reserved` with the same details and record nothing; a refused
adopted launch leaves its adoption key unused.
`POST /api/v1/adoption-resolution/adopted-sessions` returns the same status and
code with no details, as that route does for every refusal. `coven run` and
patch sessions fail with a message naming the holder and start nothing. An
automation occurrence is settled as failed before launch, with the reason in
the scheduler's report. The check runs where the session row is inserted, in
the same transaction, so a launch path cannot skip it. With no active reservation it is one read and these paths
behave exactly as before; sessions that were not dispatched still never hold a
root against each other.

Writers the daemon cannot see (editors, other tools, processes started outside
Coven) are never covered.

### After a daemon restart

A daemon that restarts marks the sessions its predecessor was hosting
`orphaned`, and its liveness sweep does the same for a session whose process it
can no longer find. The daemon keeps no process id, so it cannot tell whether an
orphaned session is still writing. A dispatched session therefore keeps its
root while `orphaned`: a dispatch or an ordinary launch into that root is
refused with `409 project_root_reserved`, the record still carries `dispatch`,
and a repeated `requestId` still returns it.

Nothing settles an orphaned session on its own. The owner frees the root with

```sh
coven dispatch release <sessionId>
```

which records the release time as `dispatch.releasedAt` and leaves the session
record otherwise unchanged. It runs against the local store, so it is available
to the owner of the Coven home and to nobody else. It refuses a session that is
still `created` or `running`, because killing that session is what releases a
live hold, and it refuses a session that was not dispatched. A session that has
already settled reports that it no longer holds its root.

### Responses

| Status | Body | Meaning |
| --- | --- | --- |
| `201` | `SessionRecord` with `dispatch` | Admitted and launched. |
| `200` | `SessionRecord` with `dispatch` | `requestId` was already admitted for the same request. The record is the original session as it is now; nothing is launched. |
| `400` | `invalid_request`, `unknown_familiar` or `dispatch_permission_unsupported` | Refused before anything was reserved or started. |
| `403` | `forbidden` | The request arrived over TCP. |
| `409` | `project_root_reserved` or `dispatch_request_conflict` | The root is held, or `requestId` was already used with a different request or its session no longer exists. |
| `423` | `maintenance_locked`, `maintenance_state_invalid` or `maintenance_gate_unavailable` | As for an ordinary launch. |
| `500` | `launch_failed` | The session row is marked `failed`, which releases the root. `details.sessionId` names it. |

A request is recognized as the same by its members as sent: `requestId`, both
familiars, the root, the permission, harness, launch mode, model, prompt and
title. Member order does not matter. A repeated request is answered before
anything about the present is checked, so a retry still returns its session
after the root, a familiar or the harness has been removed. The same
`requestId` with a different spelling of the root is a different request.

A dispatched session's record carries one extra member, on this route and on
`GET /api/v1/sessions/:id`:

```json
{
  "dispatch": {
    "requestId": "1f0c2a9e5b7d4c3e8a6f0b1d2c3e4f5a",
    "callerFamiliarId": "nova",
    "permission": "read-only",
    "reservedAt": "2026-12-15T16:00:00Z"
  }
}
```

`dispatch.releasedAt` is present only after the owner released the root of an
orphaned session.

The attribution belongs to the session the dispatch created. A later session
that reuses the id of a deleted dispatched session, which external registration
allows, has no `dispatch` member and holds nothing.

A session that was not dispatched has no `dispatch` member, and its record is
byte-for-byte what it was before this route existed.

## Session record shape (`v1`)

In `v1`, session responses stay as raw JSON objects using the Rust daemon's snake_case field names.

Endpoints that return this shape:

- `GET /api/v1/sessions` → `SessionRecord[]` or the paginated envelope, see
  [Session list pagination (`v1`)](#session-list-pagination-v1)
- `POST /api/v1/sessions` → `SessionRecord`
- `POST /api/v1/adopted-sessions` → `SessionRecord`
- `POST /api/v1/dispatched-sessions` → `SessionRecord` with `dispatch`, see
  [Dispatched sessions](#dispatched-sessions-post-apiv1dispatched-sessions)
- `GET /api/v1/sessions/:id` → `SessionRecord`
- `POST /api/v1/sessions/external` → `SessionRecord`
- `POST /api/v1/sessions/:id/complete` → `SessionRecord`

```json
{
  "id": "session-1",
  "project_root": "/repo",
  "harness": "codex",
  "title": "Fix the tests",
  "status": "running",
  "exit_code": null,
  "archived_at": null,
  "created_at": "2026-05-09T06:43:00Z",
  "updated_at": "2026-05-09T06:43:05Z",
  "conversation_id": null,
  "familiar_id": null,
  "execution_binding": null,
  "labels": [],
  "visibility": "private",
  "external": false,
  "transcript_path": null
}
```

`execution_binding` is `null` for every session launched without a Psyche
binding; it is never omitted from the payload. A session launched with a
bound `executionBinding` request field serializes the full stored
`psyche.execution_binding.v1` object here instead, unchanged by archive
state, cursor position, or lifecycle status. See
[Psyche execution binding contract (`v1`)](#psyche-execution-binding-contract-v1).

The `external` field is `true` for sessions registered via `POST /api/v1/sessions/external`; it is `false` for all daemon-launched sessions. The `transcript_path` field carries the absolute path to the external session's transcript file when provided at registration; it is `null` for daemon-launched sessions and for external sessions where no path was supplied.

Classify the row kind before interpreting `status`. Synthetic `active` rows can appear in raw store or list output, but `active` is not a harness-session state.

| Harness-session status | Terminal? | Meaning |
|---|---|---|
| `created` | No | Ledger row exists before runtime ownership. On an adopted launch, an authoritative runtime exit may move it directly to `idle` or a terminal status before activation; the later `created -> running` compare-and-set then returns false and does not overwrite that winner. A definitive runtime-establishment failure conditionally moves only a still-`created` row to `failed`; failure to persist that transition leaves retained ambiguity. Stale unowned rows without launch-adoption or historical reservation evidence recover to `failed`. |
| `running` | No | Reported live state. Inspect `external` to determine whether Coven owns and supervises the runtime. |
| `idle` | No | Reusable daemon/socket conversational session is waiting for more work after a successful exit. For an adopted row, the exit writer may persist `idle` from either `created` or `running`; `idle` is authoritative but nonterminal. |
| `completed` | Yes | Harness session completed successfully. |
| `failed` | Yes | Launch or execution failed, including a successfully persisted adopted `created -> failed` runtime-establishment transition. |
| `killed` | Yes | Terminal in the current ledger. This status is not proof that process termination was acknowledged. |
| `orphaned` | Yes | Runtime ownership was lost and the outcome remains unresolved. |

Archive is not a session status. It is stored separately in `archived_at`; archive and summon preserve the existing lifecycle status of every non-running session, including `created` and `idle`.

External `running` sessions are not daemon-control targets: `POST /api/v1/sessions/:id/input` returns `409 session_not_live` because Coven has no owned live runtime, and `POST /api/v1/sessions/:id/kill` returns `422 external_session_not_killable` as documented below.

## Session list pagination (`v1`)

`GET /api/v1/sessions` serves two response shapes and the query selects between
them. The daemon inspects only `limit`, `cursor`, and `includeArchived`: any one
of the three switches it to the paginated envelope below, and when none of them
is present it returns the inherited unpaginated `SessionRecord[]` — so an empty
query and a query carrying only unrelated parameters both yield the array.
Sessions are ordered newest first by `created_at`, then by `id` descending as
the tiebreak.

### Query parameters

| Parameter        | Required | Description                                                        |
|------------------|----------|--------------------------------------------------------------------|
| `limit`          | No       | Sessions per page, 1–1000. Defaults to 100 when the envelope is selected by another parameter. |
| `cursor`         | No       | Opaque continuation from a previous page's `next_cursor`.          |
| `includeArchived`| No       | `true` or `false`. Defaults to `false`, which keeps the `archived_at IS NULL` filter. |

An out-of-range `limit`, a non-boolean `includeArchived`, or a cursor the daemon
cannot decode is a `400 invalid_request`.

### Response envelope

```json
{
  "sessions": [
    { "id": "session-2", "created_at": "2026-05-09T06:43:00Z" },
    { "id": "session-1", "created_at": "2026-05-09T06:42:00Z" }
  ],
  "next_cursor": "<opaque page cursor>"
}
```

`sessions` carries full [session records](#session-record-shape-v1); the sample
above elides their fields. `next_cursor` is `null` on the last page, so a client
pages until it is `null` rather than until a page comes back short.

Note the key is snake_case, matching the [session record
shape](#session-record-shape-v1) rather than the camelCase `nextCursor` of the
[event envelope](#event-record-shape-and-cursor-pagination-v1). A client that
reads `nextCursor` here decodes nothing, cannot tell that from a genuine last
page, and silently truncates at the first page.

The cursor is URL-safe base64 without padding, so it is safe to place in a
query string verbatim, and it is opaque: it encodes the last row's sort key,
which keeps it stable while rows are inserted ahead of it. Clients must not compose one —
only echo back what the daemon issued. A daemon old enough to predate this
envelope answers a `limit` or `cursor` query with the plain array instead, so a
client that decodes the envelope should treat that as a version mismatch rather
than an empty page.

## `POST /api/v1/sessions/external`

Registers a session that is already running outside the daemon (for example, the engine's interactive TUI). The daemon creates a ledger row with `external: true` and does not own the PTY or lifecycle.

### Request body

```json
{
  "id": "sess-engine-abc",
  "projectRoot": "/repo",
  "harness": "coven-code",
  "title": "coven-code session",
  "transcriptPath": "/repo/.claude/sessions/sess-engine-abc.jsonl"
}
```

| Field            | Type   | Required | Description                                                                 |
|------------------|--------|----------|-----------------------------------------------------------------------------|
| `id`             | string | Yes      | Session id. Must be non-empty after trimming whitespace.                    |
| `projectRoot`    | string | Yes      | Absolute path to the project root. Must be non-empty after trimming.       |
| `harness`        | string | Yes      | Harness identifier (e.g. `"coven-code"`). Must be non-empty after trimming.|
| `title`          | string | No       | Display title. Defaults to `"External session"` when absent or empty.      |
| `transcriptPath` | string | No       | Absolute path to the external session's transcript file. Stored as-is; the daemon does not read or validate the path. |

Session ids use the inherited raw `v1` routing described under
[Reusable Rust client](#reusable-rust-client). Do not percent-encode them while
claiming `coven.daemon.v1`; doing so changes the id selected by an existing
daemon.

### Responses

| Status | Condition                                                                                          |
|--------|----------------------------------------------------------------------------------------------------|
| `201`  | Session did not exist; row created. Body: the new `SessionRecord`.                                 |
| `200`  | An external session with this id was already registered (idempotent re-register). Body: the existing `SessionRecord`. |
| `409`  | `session_id_conflict` — a daemon-managed (non-external) session with this id already exists. The daemon refuses to alias it. |
| `400`  | `invalid_request` — malformed JSON or a required field is missing or blank.                        |
| `400`  | `request_adoption_invalid` — the request supplies `requestAdoption` at all. External registration is not an adoption location. This check runs immediately after JSON parsing and wins when both reserved fields are supplied. `details.fields` is `["requestAdoption"]`. |
| `400`  | `execution_binding_invalid` — after the request-adoption check, the request supplies `executionBinding` at all. Coven does not supervise an externally registered runtime and cannot honor bound-operation guarantees for it. This check still precedes every registration field. `details.fields` is `["executionBinding"]`. |

On success the response body is the full `SessionRecord` as described in [Session record shape (`v1`)](#session-record-shape-v1), with `external: true` and `status: "running"`.

## `POST /api/v1/sessions/:id/complete`

Marks an externally-registered session finished. The daemon updates the session status based on `exitCode` and returns the updated `SessionRecord`.

### Request body

```json
{
  "exitCode": 0
}
```

| Field      | Type    | Required | Description                                                                                   |
|------------|---------|----------|-----------------------------------------------------------------------------------------------|
| `exitCode` | integer | No       | Process exit code. Absent, `null`, or `0` → status becomes `"completed"`. Any nonzero value → status becomes `"failed"`. |

### Responses

| Status | Condition                                                                                  |
|--------|--------------------------------------------------------------------------------------------|
| `200`  | Session updated. Body: the updated `SessionRecord` with the new `status` and `exit_code`.  |
| `404`  | `session_not_found` — no session with this id exists.                                      |
| `422`  | `not_external_session` — the session exists but was not registered as external. For daemon-managed sessions use `POST /api/v1/sessions/:id/kill`. |

### Kill on an external session

`POST /api/v1/sessions/:id/kill` returns `422 external_session_not_killable` when the target session has `external: true`. The kill endpoint is only valid for daemon-managed sessions.

## Coven Calls ledger (`v1`)

The Coven Calls ledger records one familiar handing work to another. A call is
recorded when a launch names both familiars, and it is closed when the callee
session ends. The ledger is a display and follow-up record. It does not grant
or check who may call whom: delegation authority is not enforced by Coven.

A call is recorded by:

- `POST /api/v1/sessions` and `POST /api/v1/adopted-sessions` when the request
  carries both `familiarId` and `callerFamiliarId`;
- `coven run --familiar <callee> --caller-familiar <caller>` (see
  [Recording a call from `coven run`](#recording-a-call-from-coven-run));
- the interactive chat, for its own delegations.

### `GET /api/v1/coven-calls[?sessionId=&familiarId=]` and `GET /api/v1/coven-calls/:id`

```json
{
  "ok": true,
  "lifecycle": "coven.calls.lifecycle.v1",
  "calls": [
    {
      "id": "0c0f5a3e-7a0e-4a52-9a2e-0f4b8f4a2d11",
      "callerFamiliarId": "cody",
      "calleeFamiliarId": "sage",
      "request": "Summarize the release notes",
      "status": "completed",
      "createdAt": "2026-12-06T10:00:00.000Z",
      "endedAt": "2026-12-06T10:05:00.000Z",
      "sessionId": "5f0c7f4e-1f2b-4d9c-8f43-2b6a2f0f9a10",
      "artifact": "The release adds two commands and removes one flag."
    }
  ]
}
```

The detail route returns `{ ok, lifecycle, call }` with the same record, or
`404 call_not_found`. Calls are listed oldest first.

| Query parameter | Meaning |
|---|---|
| `sessionId` | Only the call whose callee session is this id. |
| `familiarId` | Only calls this familiar made or received. |

Both may be given; a call must match both. Values are URL-decoded. A filter
that matches nothing, including one given with an empty value, returns an
empty `calls` array.

`lifecycle` names this contract. A response that carries it checked every
`running` record against its session and applied the filters. A response
without it comes from an older daemon: any `status` may be stale, and the
query parameters were ignored.

| Field | Type | Description |
|---|---|---|
| `id` | string | Call id. |
| `callerFamiliarId` | string | The familiar that handed the work over. |
| `calleeFamiliarId` | string | The familiar that received it. |
| `request` | string | The prompt after the same privacy redaction as stored session output, cut to 300 characters and then ended with `…`. |
| `status` | string | `running`, `completed`, `failed`, `cancelled`, or `unknown`. `unknown` is only ever reported, never stored. |
| `createdAt` | string | When the call was recorded. |
| `endedAt` | string, optional | When the callee session ended. Absent while `running` or `unknown`, and when a read cannot tell (see [What a read reports](#what-a-read-reports)). |
| `sessionId` | string, optional | The callee session. |
| `parentSessionId` | string, optional | The caller's own session, when the launcher named one. |
| `artifact` | string, optional | The callee's final assistant text. Absent means no result was reported. |
| `artifactTruncated` | `true`, optional | Present only when `artifact` was cut at the limit. |
| `statusSource` | `"session"`, optional | Present only when `status` was derived from the callee session on this read. Never stored. |

### How a call is closed

When a session that has a `running` call ends, the call is closed once, by
`sessionId`: `status` becomes the session's outcome, `endedAt` the session's
`updated_at`, and `artifact` its result. A closed call is never rewritten,
whatever happens to the session afterwards.

| Session status | Call |
|---|---|
| `completed`, `idle` | closed as `completed` (`idle` is a finished turn of a conversation that can take another) |
| `failed` | closed as `failed` |
| `killed`, `cancelled` | closed as `cancelled` |
| `created`, `running` | stays `running` |
| `orphaned`, or no such session | not closed; reported as `unknown` |

The call is closed by whichever of these ends the session: the daemon
recording a daemon-hosted session's exit, `POST /api/v1/sessions/:id/kill`,
`POST /api/v1/sessions/:id/complete`, or `coven run` finishing its own run. A
session that ended before its launch recorded the call is closed as the call
is recorded.

`orphaned` is deliberately not final. A late exit still overwrites it with the
harness's real result, and daemon startup marks every `running` row
`orphaned`, including a `coven run` that is still working. Closing the call on
`orphaned` would record a failure for work that then succeeds, and a closed
call is never rewritten. If the session later ends, its call is closed with
that outcome.

### `artifact`

`artifact` is the text the harness last reported as its reply. A `result`
frame ends a turn: that turn's reply is the frame's `result`, or else the
text of the turn's newest top-level `assistant` frame (a frame with
`parent_tool_use_id` set belongs to a subagent and is skipped). The artifact
is the reply of the last turn, or the assistant text of a turn that was still
in progress. A last turn that reported no text leaves the call without an
`artifact`; an earlier turn's reply is never used for it. A harness that
prints plain text reports no assistant text either.

For a daemon-hosted session the reply is read from the newest stored output,
at most 256 events and 2 MiB; `coven run` takes it from the frames it relays.
Either way it passes the same privacy redaction as stored session output
before it is written.

`artifact` holds at most 16,384 UTF-8 bytes. Longer text is cut on a character
boundary and `artifactTruncated` is `true`. The full reply stays in the
session's events.

### What a read reports

Reading never writes. A record the ledger still says is `running` is checked
against its callee session on every read:

- the session ended: the call reports that outcome, with
  `statusSource: "session"`. `endedAt` is the time of the session's exit
  event when that is its newest event, and otherwise the session's
  `updated_at`. For an archived session with no exit event `endedAt` is
  absent, because archiving rewrites `updated_at`;
- the session is `orphaned` or is not in the store: the call reports
  `unknown`, with `statusSource: "session"` and no `endedAt`. It never
  reports success;
- the session is `created` or `running`, or the record names no session: the
  call is reported as recorded.

This covers records written before calls were closed, and a launcher that was
killed before it could close its call. The stored record is left as it is;
there is no command that rewrites old records.

### Where calls are stored

Calls are rows of the Coven store (`coven.sqlite3`). A call is recorded or
closed when its transaction commits. Every call is kept: there is no retention
limit, and nothing prunes old calls. Both routes return every call that
matches, without pagination. Use `sessionId`, `familiarId` or a call id to ask
for less.

`~/.coven/cave-coven-calls.json` is a transitional copy of the whole history,
for programs that read the file directly and for an older Coven. Coven
rewrites it after each call it records or closes, and a concurrent settler
(such as Stop racing with process exit) waits for or publishes a lagging copy
before returning. New clients must use the routes above.

- **The copy can be behind.** When it cannot be written, the call is still
  stored and Coven prints a warning. It is written again at the next change or
  daemon start.
- **Another program's changes are taken in.** An older Coven writes only the
  file. Reads include its records at once, and the daemon's next start or the
  next recorded or closed call stores them. The daemon does this in the
  background, so a long history does not delay its start. Records are matched by id: a new
  one is added, and one the store has as `running` can be closed. A closed
  call is never changed or reopened, and a record missing from the file is not
  deleted.
- **A copy that is not valid JSON is an error.** Reads fail and name the file,
  because it may hold records the store does not. Coven does not overwrite it.
  New calls are still recorded. Repair the file or move it away.
- **If the store cannot be opened,** reads answer from the copy as long as no
  selected call needs its session to say how it ended.

`coven reset --feature metadata` removes calls from the store and moves the
copy to the backup. `coven reset --feature sessions` alone keeps them.

### Recording a call from `coven run`

`coven run <harness> --familiar <callee> --caller-familiar <caller> [--parent-session <id>]`
records a call once the session is live and closes it when the run ends.
`--parent-session` names the caller's own Coven session and is stored as
`parentSessionId`.

With `--stream-json`, exactly one `coven_call` event is emitted after the
session is live and before any harness output:

```json
{"type":"coven_call","call_id":"0c0f5a3e-…","session_id":"5f0c7f4e-…","caller_familiar_id":"cody","callee_familiar_id":"sage","parent_session_id":null}
```

Without `--stream-json`, the id is printed as `  call:    <id>` beside the
session. These are the only two forms: `coven run` has no `--json` mode. A
client can detect support by `coven run --help` listing `--caller-familiar`.

Each refusal exits non-zero and ends its stderr message with the code in
parentheses. All but the last are decided before a session exists and write
nothing to stdout:

| Code | Refused because |
|---|---|
| `caller_familiar_requires_familiar` | `--caller-familiar` was given without `--familiar`. |
| `caller_familiar_is_callee` | The caller and the callee are the same familiar. |
| `unknown_caller_familiar` | The caller is not declared in `familiars.toml`. |
| `unknown_familiar` | The callee is not declared in `familiars.toml`. |
| `unknown_parent_session` | `--parent-session` names no session in the local store. |
| `parent_session_familiar_mismatch` | The parent session belongs to a familiar other than the caller. |
| `continue_familiar_mismatch` | A continued session's familiar differs from the callee named for this call. |
| `call_record_failed` | The call could not be stored or the call could not be announced. The session already exists: it is marked `failed`, the harness is not started, and a stream that has begun ends with an error `result` event. |

`--parent-session` without `--caller-familiar`, and `--caller-familiar` with
`--detach`, are usage errors.

A run that stops on an error after its call was recorded, for example
because its stdout was closed, ends its session and its call as `failed`.

## Main session (`v1`)

Home — the single persistent chat on mobile and desktop — never carries a
harness conversation id. The daemon keeps one **main-session pointer** per
scope (`instance:main` by default; `scope` may name another key matching
`[a-z0-9:_-]`) that records the harness, familiar, project root, current
conversation id, and the `sessions` row currently hosting it. The daemon
decides init-versus-resume; clients only send prompts.

The pointer is created by the first turn and keeps its harness, familiar, and
project root for its lifetime. A turn that names different values is a
`409 main_session_mismatch`, never a silent switch: reset to change them. A
scope can also carry a [fixed permission](#read-only-scopes), which not even a
reset changes.

### `GET /api/v1/main-session[?scope=…]`

```json
{
  "mainSession": {
    "scopeKey": "instance:main",
    "familiarId": "nova",
    "harness": "claude",
    "projectRoot": "/repo/familiars/nova",
    "conversationId": "5f0d…",
    "currentSessionId": "a91c…",
    "resetCount": 0,
    "createdAt": "2026-09-29T14:00:00.000000000Z",
    "updatedAt": "2026-09-29T14:05:00.000000000Z",
    "permission": null
  },
  "currentSession": { "id": "a91c…", "status": "running", "…": "session record" },
  "hasHistory": true,
  "transcript": {
    "events": 214,
    "bytes": 1893422,
    "context": {
      "tokens": 91240,
      "window": 1000000,
      "model": "claude-opus-5-5",
      "eventSeq": 9312,
      "reportedAt": "2026-09-29T14:05:00.000000000Z"
    }
  }
}
```

`currentSession` is `null` when nothing hosts the conversation yet (before the
first launch, after a reset or rollover, or once the row was deleted).
`hasHistory` is whether any session row has ever carried the current
conversation id, which is what the next turn uses to pick `init` or `resume`.
`404 main_session_not_found` before the first turn. `mainSession.permission`
is `"read-only"` for a [read-only scope](#read-only-scopes) and `null` for
every other one.

`transcript` measures the current conversation over the same sessions as the
event stream, from events the daemon already stores (coven#1181):

- `events` and `bytes` are the count and stored payload size of its `input` and
  `output` events. They approximate transcript size: the prompt that launches
  a process is handed to the harness rather than stored as an event, and
  retention can delete history.
- `context` is the context occupancy the harness last reported, or `null` when
  none is known. For Claude it is the newest top-level model call's usage
  (uncached input plus cache reads plus cache writes; subagent calls are
  excluded). After the harness reports a compaction, `context` is `null`
  until the next model call: the earlier reading is stale, and a compaction's
  own size counts only the summarised messages, not the system prompt and
  tools. `window` is the model's context window from the harness's result
  frame, or `null` when not reported. `eventSeq` is the cursor of the event that
  completed the report. Codex's plain-text output reports no usage, so its
  `context` is `null`. Reports are read from the conversation's newest 512
  output events or 4 MiB, whichever is smaller; an older report reads as
  `null`, never as a stale value.

`lastCompaction` is the newest daemon compaction of the current conversation,
or `null`: `id`, `conversationId`, `sessionId` (the host it was sent to),
`state` (`requested`, `compacted` or `failed`), `fillTokens` and
`windowTokens` (the reading that triggered it), `requestedAt`, `settledAt`,
`preTokens` and `postTokens` (as the harness reported them), and `reason` for
a failure; once compacted, `flushState` (`appended`, `empty` or `failed`),
`flushPath` (the daily note, relative to the familiar's workspace) and
`flushReason`. See [Compaction](#compaction).

### `GET /api/v1/main-session/events`

Streams the current main conversation as UTF-8 `text/event-stream`. Optional
`scope` has the same meaning and validation as `GET /main-session`. This route
uses the same owner-local IPC permissions, TCP Host/Origin guard and trusted
proxy boundary as the other session read routes. It does not add public access,
a bearer-token bypass, or a mobile-gateway route. It uses the shared route/version
and context-admission gates with their existing read-request semantics.

Each default `message` event carries the existing event record JSON (including
`seq`, `id`, `session_id`, `kind`, `payload_json`, `created_at`):

```text
id: 314
data: {"seq":314,"id":"event-id","session_id":"session-id","kind":"output","payload_json":"{...}","created_at":"..."}

```

Connect without a cursor to replay retained events for the current conversation.
Reconnect with `Last-Event-ID: 314` to receive only events with `seq > 314`, in
ascending sequence order, including subsequent hosting sessions in that same
conversation. Sequence numbers are global SQLite event cursors; unrelated
sessions can leave numeric gaps. Persist the ID only after consuming its complete
SSE frame. Legacy event payloads receive the same read-time privacy redaction as
the JSON events endpoint. An idle stream sends `: heartbeat` comments every 25
seconds; comments do not advance the cursor.

Reset or rollover deliberately replaces the conversation. The stream sends
`event: main_session.changed` with `data: {}` and an empty `id:` field (clearing
the EventSource reconnect cursor), then replays the replacement conversation.
Clients clear their displayed conversation on this event. An old retained cursor
from another conversation receives the same transition on reconnect. Output from
the discarded conversation is no longer part of the main-session feed. Ordinary
turn/resume rebindings within the same conversation do not reset the cursor.

The daemon admits at most 16 simultaneous SSE streams, leaving ordinary request
capacity available. It loads one event at a time, checks stored size before
loading payloads, and limits both loaded fields and encoded event JSON to 1 MiB.
No producer queue, transaction or scope lock waits on a network write. Each frame
has a five-second write deadline; a blocking socket write may overshoot by at
most one five-second write timeout. Windows pipes use nonblocking writes. Slow
readers are disconnected and can replay from their last fully consumed ID.
Streams use `Cache-Control: no-store` and request disabled proxy buffering.

Before streaming: `404 main_session_not_found` for an unknown scope,
`400 invalid_request` for a malformed, repeated or nonpositive `Last-Event-ID`,
`409 event_cursor_unavailable` for a cursor no longer retained (refresh history
before subscribing without a cursor), and `503 stream_capacity` when full.
An oversized next event emits `event: error` with code
`event_response_too_large` and its `seq`, then closes without advancing the ID;
the client must surface the error rather than silently skip that event.
Retention/deletion can remove history; SSE does not extend the store's retention
policy or promise replay of deleted events.

### `POST /api/v1/main-session/turn`

```json
{
  "prompt": "what did we decide about the mobile app?",
  "projectRoot": "/repo/familiars/nova",
  "scope": "instance:main",
  "harness": "claude",
  "familiarId": "nova",
  "model": "anthropic/claude-sonnet-4.5",
  "attachments": ["notes/mobile.md"]
}
```

`prompt` is required. `projectRoot` is required on the first turn (it must be
an existing directory) and optional afterwards. `harness` defaults to `claude`
and `familiarId` to `nova` on creation; the familiar must be declared in
`familiars.toml` exactly as for `POST /sessions`. `model` is forwarded to the
launch when a launch happens. Main-session continuity supports `claude` and
`codex`; other harnesses return `400 unsupported_main_session_harness`.

`attachments` is an optional array of at most 16 file paths. Relative paths
resolve against the session's project root; absolute paths must also remain
inside that root after symlink resolution. Each path must name an existing
regular file. Clients must stage uploads in the project before calling this
route. The daemon appends the canonical paths as a JSON list of file references
to the prompt, on both launch and live input. It does not embed file contents
or bypass harness file-access permissions. Invalid attachments return `400`
before creating a pointer or delivering input.

The daemon then does one of two things, and the response says which:

- **`202` `mode: "input"`** — the bound process is live and accepts streaming input, so the prompt
  was piped into it exactly as `POST /sessions/:id/input` would. The body
  carries `session` and `mainSession`.
- **`201` `mode: "launched"`** — nothing live hosts the conversation, so a
  session was launched through the same path as `POST /sessions` with
  `launchMode: "stream"` (when the harness declares stream support, else
  `nonInteractive`), `conversation: {mode, id}` where `mode` is `"resume"`
  when the conversation has history and `"init"` when it has none, and
  `conversationId` set to the pointer's id. The pointer is bound to the new
  row using the harness-reported native conversation identity. The body carries `conversation` (`"init"` or `"resume"`), `session`,
  and `mainSession`.

A live one-shot process or a pending startup returns `409 main_session_busy`.
If a resumed conversation is stale, the daemon archives it, records a
`main_session.rollover` event, and retries the same prompt and attachments once
as a fresh conversation. Startup identity observation and initial prompt
delivery share a 30-second budget. If process cleanup fails, its session stays
tracked and busy until the runtime can confirm it has exited.

Every gate the composed routes enforce applies unchanged: harness validation,
familiar resolution, the maintenance writer gate, authority, and context
admission. Their error envelopes are returned as-is. When such a refusal hits
the very first turn, the just-created pointer is removed again, so the next
turn is a clean first turn rather than a mismatch.

Turn, reset, and rollover are serialized per `scope`: each holds an
exclusive lock (`$COVEN_HOME/main-session-locks/`) for its whole
read → launch or rotate → bind sequence, so two requests for the same Home
never launch the same conversation twice and a reset cannot land between a
launch and its bind. If the pointer still moves under a launch (a writer
outside the daemon), the turn stops the session it just launched and answers
`409 main_session_changed` with `stoppedSessionId` and the current
`mainSession`; retry the turn. `GET` takes no lock.

#### Read-only scopes

A first turn may carry `"permission": "read-only"`. The permission is then
fixed for the scope. Every later launch of it runs under the same policy: a
resume, the turn after a kill, a rollover, a reset, a reply continuation. Later
turns may omit the field. Clients must observe
`capabilities.mainSessionReadOnly === true` first, because an older daemon
ignores the field and launches without it.

- `read-only` is the only value; any other is `400 invalid_request`. Omit the
  field for an ordinary scope.
- A turn or reset that names `read-only` on an ordinary scope is
  `409 main_session_mismatch` with `permission` in `details.fields`. Nothing
  changes an existing scope's permission, so use a separate scope, such as
  `familiar:nova:reader`.
- Only the bundled Claude adapter is supported. Another harness, on the first
  turn or in a reset, is `400 unsupported_main_session_permission`.

The launch uses Claude plan mode with `--tools Read,Glob,Grep`,
`--strict-mcp-config`, no operator `--mcp-config`, and its own settings file,
which denies edits, the shell, subagents, web access and MCP tools and turns
hooks off. See the
[Claude Code permission policy](CLAUDE-PERMISSIONS.md#read-only-main-session-scopes).

Hooks run commands without asking any permission rule, so a turn is refused
with `409 main_session_permission_unenforceable` while the project's
`.claude/settings.json`, or one in a parent directory up to the repository
root, defines hooks, enables a plugin, names a helper command such as
`apiKeyHelper`, or cannot be read. This is checked before every turn, including
one for a live session, and a refused first turn creates nothing.

This is enforced by Claude Code, not by the operating system. `Read` is not
confined to the project root, and administrator-managed settings and hooks
still apply. [Compaction](#compaction) of a read-only scope writes no daily
note.

### `POST /api/v1/main-session/reset`

Body optional: `{ "scope": "…", "reason": "…", "harness": "…",
"familiarId": "…", "projectRoot": "…" }`. The user's clean slate: rotates the
conversation id, clears the binding, increments `resetCount`, kills the
previous session's process if it is still running (best effort), records a
`main_session.reset` event on that session naming both conversation ids and
the reason, and archives it.

`harness`, `familiarId`, and `projectRoot` are optional replacements, applied
in the same store transaction as the rotation; an omitted field keeps its
current value. `permission` is not among them: a reset keeps it, and one that
names a different value is `409 main_session_mismatch`. Reset is the only way to change the others, which is what the turn
route's `409 main_session_mismatch` and `409 main_session_project_root_missing`
ask for. A non-null replacement must be a non-empty string, otherwise reset
returns `400 invalid_request` without rotating. The replacement harness must
be `claude` or `codex`; a replacement project root is canonicalized and must
be an existing directory. These checks run before mutation. Familiar existence
is checked at the next launch, which returns the ordinary launch error for an
unknown familiar; another reset can correct it. The event is stored through
the instance's `privacy.toml` policy. Returns `200` with `mainSession`,
`previousConversationId`, `previousSessionId`, and `archived`. The next turn
launches with `conversation.mode = "init"`. `404 main_session_not_found`
before the first turn.

### `POST /api/v1/main-session/rollover`

Body: `{ "conversationId": "…", "scope": "…", "reason": "…" }`.
`conversationId` is required: it is the conversation id the caller saw fail.
The pointer is rotated only if it still holds that id. If a reset or an
earlier rollover already replaced it, the response is `409
main_session_conversation_changed` with the current `mainSession`, nothing
changes, and the caller should simply retry its turn. This keeps a late or
duplicate report from rotating away a fresh conversation that works.

Otherwise the response is the same as reset's (rollover never changes the
harness, familiar, project root, or permission), for recovery from a conversation id the
harness no longer recognises: the same rotation, event kind
`main_session.rollover` (default reason `stale-conversation`), archive of the
previous row, **no** kill and **no** `resetCount` increment. This explicit route
remains available to callers reporting a failed conversation. During `/turn`,
the daemon itself observes native startup records and recognized stale-resume
diagnostics, cleans up the rejected launch, and performs the rollover and one
fresh retry automatically. Automatic rollover compares the complete pointer
generation so a concurrently replaced binding cannot be rotated away.

### Compaction

The daemon compacts a Claude main session before Claude's own automatic point
(coven#1181). No route triggers it; the daemon's scheduler tick decides:

- **When.** The host process is idle, the transcript's `context` reading has
  reached 60% of its reported `window`, and no compaction of the conversation
  is still open. No reported window means no daemon compaction. A failed
  compaction holds off the next attempt for 30 minutes. Compaction cannot
  shrink the system prompt and tools, so the first reading after a compaction
  is its floor, and the next one waits until the fill is 10% of the window
  above it.
- **How.** The daemon sends `/compact` with fixed summary headings (Decisions,
  Open TODOs, Constraints, Pending user asks, Exact identifiers) as an `input`
  event on the host session, and asks for the durable facts the
  conversation's own messages established, worth keeping beyond it, between
  `<durable-facts>` and `</durable-facts>` lines. Restatements of system
  prompts or instruction files such as `CLAUDE.md` are excluded. Claude compacts natively, with no rotation: the conversation id and
  its feed continue.
- **Evidence.** The first `result` after the request ends it. A
  `compact_boundary` before that result settles it `compacted` and records a
  `main_session.compacted` event on the host session, so it is in the event
  stream:

  ```json
  {
    "scopeKey": "instance:main",
    "conversationId": "5f0d…",
    "compactionId": "1b9e…",
    "trigger": "manual",
    "fillTokens": 612480,
    "windowTokens": 1000000,
    "preTokens": 612502,
    "postTokens": 2310,
    "summary": "…",
    "summaryTruncated": false,
    "flush": { "state": "appended", "path": "memory/2026-10-19.md", "facts": 4 }
  }
  ```

  `summary` is Claude's summary without the durable-facts block, at most
  16 KiB (`summaryTruncated` says if it was cut), passed through the
  instance's privacy policy like other events.
  `trigger` is as Claude reported it: `manual`, because the daemon issued the
  command. A result without a boundary, a host that stops first, or no result
  within 10 minutes settles it `failed` with a `reason` in `lastCompaction`.
  The request is recorded before the input is sent, and settlement reads only
  what the host emitted afterwards. After a daemon crash, the next tick
  settles the open request from that evidence, and no second `/compact` is
  sent while one is open.
- **Daily-note flush.** Settlement appends the durable facts to the
  familiar's daily note, `<workspace>/memory/YYYY-MM-DD.md` (the daemon's
  local date), under a `### Home compaction, HH:MM` heading and a
  `<!-- coven:main-session-compaction <id> -->` marker. The daemon only
  appends; it never truncates or rewrites a note. It refuses a `memory`
  directory or note that is a symlink, creates `memory` when it is missing,
  and requires the workspace itself to exist. A settlement repeated after a
  crash finds its marker and appends nothing. Facts are single lines with
  terminal escapes and control characters removed, at most 50 of 1 KiB each.
  `flush.state` is `appended` (with `path` and the fact count), `empty` when
  Claude listed none, or `failed` with a `reason` (no block, no familiar, a
  refused or failed write). A failed flush never fails the compaction, and
  summaries are never written to `MEMORY.md`.

### Runtime notices (the main-session inbox)

Daemon components can post a **notice** into a scope's main session: an
automation that finished, a hub job that returned, a handoff that was
acknowledged. Notices are stored per scope (`session_notices`) and are the
"sub-agents report back into Home" path. Posting is daemon-internal in this
version; an authenticated local-client route is a separate decision.

Delivery happens in one of two ways, and never silently:

- **Drained on the next turn.** `POST /main-session/turn` reads every pending
  notice for its scope, oldest first, and prepends them to the prompt as a
  runtime-notice prelude. The notices are marked delivered (with the session
  id that received them) only once the prompt has reached a process, so a
  turn that is refused, busy, or has its launch retained leaves them pending.
- **Delivered as their own turn.** When a notice is posted while the bound
  stream process is idle, every pending notice for the scope is sent as a
  single prelude-only message under the scope gate. Each submitted stream
  turn remains busy until its terminal result record arrives. A notice
  posted mid-turn stays in the durable inbox for the next turn. Unknown
  runtime state, a live one-shot process, a pending startup, or no live
  process also leaves the notice queued.

The prelude is explicit, untrusted framing. Each notice is wrapped as

```text
[Coven runtime notice: <created_at> <source_kind>[:<source_id>]]
  <body, every line indented>
[End of Coven runtime notice]
```

under a fixed header that says the notices came from daemon components, not
the user. Notice bodies are sanitized before rendering: control characters
other than newline and tab are dropped, Unicode line and paragraph separators
count as line breaks, and any body line that imitates the framing is escaped,
so a notice can neither close its own block early nor open another. A source
id, which is rendered into the framing line, is limited to `[A-Za-z0-9._:-]`. The user's text follows the prelude verbatim. A notice is never
presented as user or system text.

Pending notices are capped at 20 per scope: a 21st pending notice drops the
oldest. A notice posted with a `context_key` replaces any pending notice with
the same key, so a source that reports repeatedly on one subject leaves only
its latest word. Delivered notices are kept as history and are never
replaced or capped away. Notice bodies are limited to 16 KiB.

#### Automation results

A routine whose definition carries `"outputTarget": {"kind": "main-session"}`
delivers each settled run's result into the instance main scope
(`instance:main`). It is the first target certified against the atomic
delivery bar written in `crates/coven-cli/src/automations/definition.rs`
(`DeliveryCriterion`), and every criterion names its proving test:

- The target is read from the run's pinned definition revision, so a later
  revision or a deleted routine cannot redirect or drop a settled result.
- Settlement records the obligation (`delivery.state` `pending`) in the same
  transaction as the run's terminal status, on every terminal path.
- The automation scheduler then inserts one notice (`source_kind`
  `automation`, `source_id` the run id) and records `delivered` with its
  `noticeId` in one transaction, under the scope gate. A replay converges on
  that one notice. When Home's stream process is idle the notice arrives as
  its own turn; otherwise the next turn carries it.
- A result never evicts another undelivered notice: while the scope already
  holds 20 pending notices the run stays `pending`, and it posts once a turn
  drains the inbox.
- A result that cannot be delivered records `failed` with a `reason`, and a
  run whose result cannot be read fails alone without holding back later
  runs. Delivered and failed records are immutable.

The notice body names the routine, run, outcome, any receipt id, the failure
reason for an unsuccessful run, and at most the last 4 KiB of the run's clean
(unredacted) output. Runs of every terminal status deliver. Every other
`outputTarget` value, including the reserved file-path string, is still
refused, and no per-familiar or other-principal scope is a target until runs
bind principal authority (#857).

Run reads (`coven.automations.runs`, `coven.automations.run.history.v1`,
`coven.automations.run.get.v1` and `coven.automations.occurrence.get.v1`)
carry an additive `delivery` member on runs that asked for one:

```json
"delivery": {
  "target": { "kind": "main-session" },
  "state": "delivered",
  "noticeId": "4f9c…",
  "reason": null,
  "recordedAt": "2026-10-18T09:00:05.000Z",
  "notice": {
    "state": "delivered",
    "scopeKey": "instance:main",
    "deliveredAt": "2026-10-18T09:12:40.000Z",
    "deliveredSessionId": "session-…"
  }
}
```

`notice.state` is `pending` until a main-session turn carries the notice,
`delivered` once one has, and `dropped` if the pending cap evicted it unread.

#### Hub job results

`POST /api/v1/hub/jobs/:jobId/complete` with a `resultSummary` posts the
summary into the same scope, at most once per job, and records the delivery on
the job (see the hub routes below). The notice body names the job, its outcome
and its node, followed by the summary as the executor wrote it.

## Psyche execution binding contract (`v1`)

Coven binds a session at launch to an immutable, opaque
`psyche.execution_binding.v1` tuple that Psyche defines. On every route that
treats the value as an O2 binding/proof, Coven validates the closed shape,
syntax, and contract identity. It validates expiry only for a genuinely new
adopted launch/input after exact replay and retained-conflict prechecks; exact
adopted replay and kill do not reject an elapsed tuple. (A reserved
`executionBinding` member on legacy unbound input is stripped without O2
validation, as documented below.) Coven persists an accepted launch tuple
unchanged and exact-compares it, byte for byte, on every subsequent bound
mutating request (input, kill) that must prove it. This is a
mismatch-correlation guarantee only — it detects a proof drawn from, or
matching, a different attempt's tuple. O2 by itself is **not** authentication
and did not provide uniqueness or replay protection. The additive O3
request-adoption contract now supplies those guarantees for bound launch and
input without changing O2's byte-exact proof semantics. See
[Non-goals](#non-goals) below and the normative O2 design,
`specs/psyche/O2_CONTRACT_DESIGN.md`.

### Contract identity and field naming

The named contract is `psyche.execution_binding.v1`. Requests carry it under
the camelCase field `executionBinding`, matching request conventions. The
persisted `SessionRecord` response exposes it under the snake_case field
`execution_binding` (see [Session record shape (`v1`)](#session-record-shape-v1)),
matching response conventions. The binding object itself always carries its
own `contract` member, so a stored or returned object is self-describing
independent of the wrapper field name. The health capability array is named
`executionBindingContracts` (see [Capability fields](#capability-fields)) —
distinct from the request/response field name, so it never collides by name
or type with the `executionBinding` object itself.

### JSON shape

Root (non-delegated) launch — the object contains exactly these 13 members,
no more, no fewer:

```json
{
  "familiarId": "sage",
  "executionBinding": {
    "contract": "psyche.execution_binding.v1",
    "principalRef": "principal:operator",
    "familiarId": "sage",
    "familiarSnapshotDigest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "projectDigest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "graphId": "graph-1",
    "nodeId": "node-1",
    "attemptId": "attempt-1",
    "requestDigest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
    "policyRevision": "policy:7",
    "expiresAt": "2099-01-01T00:00:00Z",
    "parent": null,
    "delegationDigest": null
  }
}
```

Child (delegated) launch requires the top-level `callerFamiliarId` and a
complete, non-null `parent` object (exactly these 4 members) and
`delegationDigest`:

```json
{
  "familiarId": "sage",
  "callerFamiliarId": "cody",
  "executionBinding": {
    "contract": "psyche.execution_binding.v1",
    "principalRef": "principal:operator",
    "familiarId": "sage",
    "familiarSnapshotDigest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "projectDigest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "graphId": "graph-2",
    "nodeId": "node-2",
    "attemptId": "attempt-2",
    "requestDigest": "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
    "policyRevision": "policy:7",
    "expiresAt": "2099-01-01T00:00:00Z",
    "parent": {
      "sessionId": "parent-1",
      "graphId": "graph-1",
      "nodeId": "node-1",
      "attemptId": "attempt-1"
    },
    "delegationDigest": "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
  }
}
```

`GET /api/v1/sessions/:id` and any session-listing route return the same
typed field values under `execution_binding`: `null` for an unbound session
(never omitted), the full typed object for a bound one.

### Field semantics

Every field is opaque to Coven. It validates syntax and contract identity on
every proof-bearing path; it validates non-expiry only for a genuinely new,
absent adoption on the dedicated launch/input routes, after replay/conflict
resolution. Coven never interprets principal, familiar, graph, node, attempt,
policy, or delegation meaning.

| Field | Nullable | Coven's obligation |
|---|---:|---|
| `contract` | No | Must equal `psyche.execution_binding.v1`; rejected otherwise. |
| `principalRef` | No | Opaque ref syntax; store and exact-compare. |
| `familiarId` | No | Opaque ref syntax; at launch, must exact-match the canonical `FamiliarContext.id` resolved from top-level `familiarId` (not merely the raw alias). |
| `familiarSnapshotDigest` | No | Digest syntax; store and exact-compare. |
| `projectDigest` | No | Digest syntax; store and exact-compare. Independent of, and never derived from or checked against, the Coven-canonical `project_root`. |
| `graphId` | No | Opaque ID syntax; store and exact-compare. |
| `nodeId` | No | Opaque ID syntax; store and exact-compare. |
| `attemptId` | No | Opaque ID syntax; store and exact-compare. |
| `requestDigest` | No | Digest syntax; store and exact-compare on bound input/kill. O2 itself defines no uniqueness or conflict detection over this field. |
| `policyRevision` | No | Opaque revision syntax; store and exact-compare. Coven never evaluates policy. |
| `expiresAt` | No | Canonical UTC RFC 3339 whole-second timestamp. Coven always checks syntax. Only a genuinely new adopted launch/input whose adoption remains absent after replay/conflict prechecks must also be unexpired; exact adopted replay and kill are exempt. |
| `parent` | Yes | `null` for a root binding; a complete 4-field object for a child binding. Coven checks referenced-session existence, a stored non-null binding, and exact familiar/graph/node/attempt correlation. It does not check parent status or liveness and never infers graph topology. |
| `delegationDigest` | Yes | `null` for a root binding; a digest for a child binding. Store and exact-compare. Coven never authorizes delegation. |

### Exact-object membership and no normalization

`executionBinding` and its nested `parent` are each a closed, exact set of
members — there is no open/extensible schema at either level:

- `executionBinding` must contain exactly the 13 members above — no more, no
  fewer, no additional ones.
- A non-null `parent` must contain exactly `sessionId`, `graphId`, `nodeId`,
  `attemptId` — no more, no fewer, no additional ones.
- Any unrecognized member key at either level is rejected with
  `execution_binding_invalid` before any other validation runs. This applies
  identically at launch and to the proof on bound input/kill.
- Coven performs **no normalization**: no trimming, no case folding, no
  Unicode normalization, no other reformatting. A value is checked against
  the syntax rule below and then stored/compared exactly as received, byte
  for byte. A same-after-normalization value is not a match — it is a syntax
  failure (`execution_binding_invalid`) if it fails raw syntax, or a mismatch
  (`execution_binding_mismatch`) on bound input/kill if it is syntactically
  valid but byte-differs from the stored value. For example, a `graphId`
  differing only in letter case from the stored value is rejected as a
  mismatch, not silently accepted.
- The same byte-exact rule extends to the top-level `familiarId` field of a
  *bound* launch (it is not itself a member of `executionBinding`, but its
  correlation against `executionBinding.familiarId` and admission both
  depend on it): it is never trimmed before use, unlike an unbound launch's
  existing `familiarId` trim/collapse-to-"no familiar" behavior, which is
  unchanged. See [Launch correlation rules](#launch-correlation-rules).

### Shape validation

| Value class | Applies to | Rule |
|---|---|---|
| Opaque ref/ID/policy-revision | `principalRef`, `familiarId` (both locations), `graphId`, `nodeId`, `attemptId`, `policyRevision`, `parent.sessionId`, `parent.graphId`, `parent.nodeId`, `parent.attemptId` | 1 to 255 ASCII bytes, matching `[A-Za-z0-9._:/-]` only. |
| Digest | `familiarSnapshotDigest`, `projectDigest`, `requestDigest`, `delegationDigest` (when present) | Exactly `sha256:` followed by 64 lowercase hexadecimal characters (71 bytes total). |
| Timestamp | `expiresAt` | Canonical UTC RFC 3339 whole-second: `YYYY-MM-DDTHH:MM:SSZ`. No fractional seconds, no non-`Z` offset. Coven validates by parsing the value as RFC 3339 and re-serializing the parsed instant through the same canonical whole-second formatter, accepting the value only if the two are byte-identical. This check does not special-case a leap second: `SS` may be the RFC 3339 leap-second value `60` in addition to `00`-`59`, because a leap-second instant round-trips unchanged through that same parse/format pair — `SS` is not restricted to `00`-`59` only. |
| Contract | `contract` | Must equal `psyche.execution_binding.v1` exactly. |

### Launch correlation rules

- The top-level, Coven-resolved canonical `projectRoot` remains Coven
  authority and is persisted unchanged as `project_root`. `projectDigest` is
  Psyche-owned, independently persisted, and never derived from or checked
  against `project_root`.
- A bound launch requires top-level `familiarId`; its absence is
  `400 execution_binding_invalid` (`details.fields: ["familiarId"]`). Unlike
  an unbound launch — which trims `familiarId` and collapses an empty or
  whitespace-only value to "no familiar" — a bound launch applies no such
  trimming to the raw top-level `familiarId` it received: the raw value must
  already be byte-exact. Any leading/trailing whitespace, or any other value
  that would only resolve or match after normalization, is rejected as
  `400 execution_binding_invalid` (`details.fields: ["familiarId"]`) before
  familiar resolution, the runtime, or the store are touched. Coven then
  runs its existing `resolve_familiar` resolution on that exact value and
  `executionBinding.familiarId` must exact-match the resolved
  `FamiliarContext.id` — not merely the raw alias supplied. A mismatch is
  `409 execution_binding_mismatch` (`details.fields: ["executionBinding.familiarId"]`)
  and no session row is created.
- **Root binding:** `parent` must be `null`, `delegationDigest` must be
  `null`, and `callerFamiliarId` must be absent from the top-level request.
  Any other combination of these three is rejected with
  `400 execution_binding_invalid`, naming the single field responsible
  (`executionBinding.parent`, `executionBinding.delegationDigest`, or
  `callerFamiliarId`). A present `callerFamiliarId` that is `null`,
  non-string, empty, or carries leading/trailing whitespace always fails at
  `callerFamiliarId`, independent of `parent`/`delegationDigest` — it is
  never collapsed into "absent".
- **Child binding:** `parent` must be a complete object, `delegationDigest`
  must be present, and `callerFamiliarId` is required. The session named by
  `parent.sessionId` must exist (`404 session_not_found`,
  `details.fields: ["parent.sessionId"]`, if it does not) and must itself
  carry a stored, non-null `execution_binding`; if it exists but is unbound,
  the response is `409 execution_binding_mismatch` naming only
  `parent.sessionId`, since no stored binding fields exist to compare. That
  parent's stored `familiar_id` must exact-match the request's
  `callerFamiliarId` (mismatch: `execution_binding_mismatch`,
  `details.fields: ["callerFamiliarId"]`), and the parent's stored
  `graphId`/`nodeId`/`attemptId` must exact-match the request's
  `parent.graphId`/`parent.nodeId`/`parent.attemptId` respectively (mismatch:
  `execution_binding_mismatch`, `details.fields` naming the bare
  `parent.graphId`/`parent.nodeId`/`parent.attemptId` path, one test per
  field).
- Parent correlation is existence and exact-match only. Coven never
  authorizes delegation policy or infers graph topology beyond the single
  parent reference given, and it does not resolve or enforce Coven Calls
  delegation authority from `callerFamiliarId`.

### Field path conventions in error `details`

`details.fields` always names exactly one static field path, never a value or
digest. The parser and exact comparator deliberately use different path
classes:

- **Absent/incomplete mutation proof** (`execution_binding_required`) applies
  to adopted input, legacy bound input, and bound kill. An entirely absent
  proof or any missing root member reports the parser's
  `executionBinding` container path. A missing member inside a non-null
  `parent` reports `executionBinding.parent`. The parser does not invent a
  missing leaf such as `executionBinding.parent.sessionId`. Launch-time
  missing membership is instead `execution_binding_invalid`, using those same
  container paths.
- **Malformed shape, contract, syntax, or launch cross-field data** is
  `execution_binding_invalid` or `execution_binding_unsupported`. Unknown or
  extra root/parent membership reports `executionBinding` or
  `executionBinding.parent`; an unsupported, otherwise string contract reports
  `executionBinding.contract`; a complete object with an invalid digest reports
  its static leaf such as `executionBinding.requestDigest`. A decoded type error
  may report its parser container. `callerFamiliarId` is bare because it is a
  top-level launch field.
- **Exact-match mismatch** (`execution_binding_mismatch`) is possible only
  after the supplied proof has a complete, accepted shape, contract, and
  syntax. Top-level binding mismatches use full paths such as
  `executionBinding.familiarId`, `executionBinding.graphId`, and
  `executionBinding.delegationDigest`. Nested parent mismatches are bare —
  `parent`, `parent.sessionId`, `parent.graphId`, `parent.nodeId`, or
  `parent.attemptId` — never `executionBinding.parent.sessionId`.
  `callerFamiliarId` mismatches are likewise bare. A malformed contract or
  digest is invalid/unsupported, not an exact mismatch.

### Persistence and API behavior

- The immutable tuple is the complete `executionBinding` object plus the
  session row's own Coven-canonical `project_root` and assigned session id.
  Nothing else is added to it.
- The binding is persisted atomically with session-row creation in a
  nullable `execution_binding_json TEXT` column on the session row; there is
  no separate binding table.
- No route may update any field of an existing session's `execution_binding`
  after creation. A stored binding round-trips deterministically, byte for
  byte, across a daemon restart.
- A `NULL` stored `execution_binding_json` is the only representation of an
  unbound session. If a non-null stored value fails to parse as valid JSON,
  or its `contract` does not equal `psyche.execution_binding.v1`, reading
  that row is a store error — it is never silently treated as unbound.
- `GET /api/v1/sessions/:id` and any listing route return the same typed
  `execution_binding` value unchanged by archive state, cursor position, or
  lifecycle status.

### Bound input and kill

On an O3 daemon, bound input is accepted only at
`POST /api/v1/sessions/:id/adopted-input`, with a complete exact
`executionBinding`, `requestAdoption`, and the existing `data` payload. The
legacy `POST /api/v1/sessions/:id/input` route returns
`request_adoption_required` only when a valid bound request omits
`requestAdoption`; if that forbidden member is supplied, the route returns
`request_adoption_invalid` at `requestAdoption`. The O2 proof portion carried
by adopted input has this shape:

```json
{
  "data": "existing input payload, unchanged shape",
  "executionBinding": {
    "contract": "psyche.execution_binding.v1",
    "principalRef": "principal:operator",
    "familiarId": "sage",
    "familiarSnapshotDigest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "projectDigest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "graphId": "graph-1",
    "nodeId": "node-1",
    "attemptId": "attempt-1",
    "requestDigest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
    "policyRevision": "policy:7",
    "expiresAt": "2099-01-01T00:00:00Z",
    "parent": null,
    "delegationDigest": null
  }
}
```

This fragment is not a complete O3 request by itself; the adopted route also
requires the closed `requestAdoption` object documented below.

`POST /api/v1/sessions/:id/kill` on a bound session, which today carries no
body, gains a JSON body carrying only the binding:

```json
{
  "executionBinding": {
    "contract": "psyche.execution_binding.v1",
    "principalRef": "principal:operator",
    "familiarId": "sage",
    "familiarSnapshotDigest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "projectDigest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "graphId": "graph-1",
    "nodeId": "node-1",
    "attemptId": "attempt-1",
    "requestDigest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
    "policyRevision": "policy:7",
    "expiresAt": "2099-01-01T00:00:00Z",
    "parent": null,
    "delegationDigest": null
  }
}
```

For adopted input, legacy bound input, and bound kill (after kill's earlier
reserved-O3 check):

- A missing or incomplete proof fails closed as
  `400 execution_binding_required`. An absent proof or missing root member
  reports `details.fields: ["executionBinding"]`; a missing nested parent member
  reports `["executionBinding.parent"]`.
- A malformed proof shape or digest fails as
  `400 execution_binding_invalid`; an unrecognized `contract` value fails as
  `400 execution_binding_unsupported`. These shape/contract/syntax failures are
  not exact mismatches.
- Only a complete, well-formed proof that byte-differs from the stored binding
  fails as `409 execution_binding_mismatch`, naming the first mismatched field
  path per the conventions above.
- **A genuinely new adopted input** whose adoption is still absent after
  replay/conflict prechecks additionally rejects an expired binding:
  `409 execution_binding_expired`,
  `details.fields: ["executionBinding.expiresAt"]`. An exact already-adopted
  input instead replays with `200` after expiry—even if the session is now
  `idle` or terminal—and performs no delivery.
- **Kill is explicitly exempt from the expiry check.** An exact-matching
  proof whose `expiresAt` has already elapsed still succeeds, because kill
  only narrows authority (stops a running attempt) and preserves operator
  safety. Kill still requires an exact match on every other field.
- Read/list/events endpoints (`GET /api/v1/sessions/:id`,
  `GET /api/v1/sessions`, event/cursor reads) require no binding proof.
  `GET /api/v1/sessions/:id` and any session-listing route return the stored
  `execution_binding` field as-is. Event/cursor reads (`GET /api/v1/events`,
  `GET /api/v1/sessions/:id/events`) do not: the `EventRecord` shape (see
  [Event record shape and cursor pagination (`v1`)](#event-record-shape-and-cursor-pagination-v1))
  carries no `execution_binding` field at all, bound or unbound — there is
  nothing to return, only nothing to prove. Coven defines correlation here,
  not authentication — read access is unchanged from today.

An unbound session still runs no O2 proof check. Unbound kill preserves its
existing status/liveness and runtime semantics, but its body is now parsed
best-effort far enough to reject the reserved `requestAdoption` member; parse
failures and every other body field remain ignored. Unbound input checks
liveness before parsing its body. If live, it rejects `requestAdoption` rather
than treating it as legacy payload data; every other field keeps its prior
shape and precedence except the now-reserved `executionBinding` key. That key
is always stripped before the writer, runtime, or persisted event, even when
malformed, because no proof validation runs for an unbound target. See
[Metadata isolation](#metadata-isolation) below. Legacy unbound launch, input,
and kill requests that supply no O3 metadata otherwise retain their prior
behavior.

#### Operation precedence

Bound launch and input use the dedicated O3 routes. Their complete
replay-before-mutable ordering is normative in
[Request ordering and durable side effects](#request-ordering-and-durable-side-effects).
The legacy launch/input routes validate O2 before applying the O3 route rule;
they never create a bound session or deliver bound input. Legacy bound launch
parses the closed binding and checks its root/child relationship plus raw
top-level familiar correlation; it has no stored proof to exact-compare and
does no parent lookup before rejecting the legacy location. Legacy bound input
runs session lookup and JSON parsing first, then parses and exact-compares the
complete O2 proof. An absent/incomplete proof returns
`execution_binding_required` at `executionBinding` or
`executionBinding.parent`; malformed shape/contract/digest and an exact
mismatch retain their distinct O2 errors. Only after a valid exact proof does
an absent `requestAdoption` return `400 request_adoption_required` at
`requestAdoption`; supplying that forbidden member instead returns
`400 request_adoption_invalid` at the same path. A live unbound input checks
liveness before body parsing and rejects a supplied `requestAdoption` as an
unbound relationship at `details.fields: ["executionBinding"]`; it is not
ignored.

Bound kill remains on `POST /api/v1/sessions/:id/kill`: session lookup occurs
first, followed by body parsing and the reserved O3 check. Any parsed
`requestAdoption` member returns `400 request_adoption_invalid` with
`details.fields: ["requestAdoption"]` before O2 proof, status, or external
processing—even when the O2 proof is malformed or the target is unbound and
terminal. A bound kill without that member then requires and exact-compares
the complete O2 proof before status/external checks and runtime kill; expiry is
deliberately skipped. A malformed bound body is `400 invalid_request` with the
route `sessionId`. An unbound body is parsed only to find the reserved O3
member; parse failures and all other fields remain ignored, preserving the O2
kill semantics.

#### Metadata isolation

`executionBinding` is proof metadata consumed entirely by the API layer; it
never reaches the harness/runtime or a recorded event, on any code path,
including error paths:

- **Input, bound session:** only the existing `data` field reaches the
  session runtime's input call; the exact-match proof above has already
  served its purpose, so the full request body is discarded in favor of
  `{"data": data}`. The persisted input event is likewise built from `data`
  only — its pre-O2 shape, containing no `executionBinding` key.
- **Input, unbound session:** every other field of the parsed body reaches
  the session runtime's input call and the persisted input event exactly as
  before O2 — legacy precedence and shape for those fields is unaffected.
  The `executionBinding` key is the one exception: it is now reserved, so if
  present it is always stripped from the body before the runtime call and
  the persisted event, even though it is never parsed or validated on this
  path (an unbound session never runs the proof steps). A malformed
  `executionBinding` value is stripped the same as a well-formed one; it is
  never a validation error here.
- **Kill:** the binding proof exists solely to satisfy the exact-match check;
  kill deliberately performs no expiry check. The proof is never passed to the
  runtime's kill call, which continues to take only the session id, and the
  persisted kill event remains the pre-O2 shape — a bare
  `{"status": "killed"}` marker, no binding fields. This holds for both bound
  and unbound sessions. An unbound kill body is parsed only enough to reject
  `requestAdoption`; every other member remains ignored, so no
  metadata-stripping step applies.

The O3 `requestAdoption` object is likewise API-only metadata and is never
passed through as input data. Adopted-operation isolation and the internal
event-correlation boundary are specified in
[Metadata isolation and privacy](#metadata-isolation-and-privacy).

### Health negotiation

`GET /api/v1/health` advertises `capabilities.executionBindingContracts`
additively (see [Capability fields](#capability-fields)):

```json
{
  "capabilities": {
    "executionBindingContracts": ["psyche.execution_binding.v1"]
  }
}
```

`executionBindingContracts` remains the additive discovery field for
standalone O2 support, including bound kill. Adopted launch and input instead
negotiate the exact `psyche.request_adoption.v1` value through
`requestAdoptionContracts` and use the dedicated routes. That O3 value
advertises the composite route contract, but every POST still carries the
complete exact O2 proof. The bundled adopted client does not independently
gate those methods on this O2 array. Legacy unbound sessions remain fully
compatible.

Externally registered (non-Coven-owned) sessions must reject any
`executionBinding` supplied at registration time (see
[`POST /api/v1/sessions/external`](#post-apiv1sessionsexternal)), because
Coven does not supervise that runtime and cannot honor bound-operation
guarantees for it.

### Error matrix

| Code | Status | Condition |
|---|---:|---|
| `execution_binding_invalid` | 400 | A launch binding is malformed, missing a required root/nested member, or contains an unknown/extra member; a launch root/child or canonical-familiar-presence rule fails; a mutation proof has malformed shape/contract-member type/digest or an unknown/extra member; or external registration supplies `executionBinding`. Missing/incomplete mutation proof membership uses `execution_binding_required`, not this code. |
| `execution_binding_unsupported` | 400 | A complete binding has a string `contract` literal other than `psyche.execution_binding.v1`; malformed member type is `execution_binding_invalid`. |
| `execution_binding_required` | 400 | Adopted input, legacy bound input, or bound kill omits the proof or supplies incomplete root/nested membership. Details use `executionBinding` for an absent proof/missing root member and `executionBinding.parent` for a missing nested parent member. |
| `execution_binding_expired` | 409 | A genuinely new adopted launch/input whose adoption remains absent after replay/conflict prechecks references an elapsed binding. Exact adopted replay and kill are exempt. |
| `execution_binding_mismatch` | 409 | A complete, shape-valid proof or launch correlation fails exact comparison. This includes parent/canonical-familiar correlation and a child launch whose `parent.sessionId` exists but has a `null` stored binding. Malformed shape, contract, or digest never reaches mismatch comparison. |
| `session_not_found` | 404 | The current session, or a child launch's referenced `parent.sessionId`, does not exist at all. Unchanged from existing behavior (see [Stable error codes](#stable-error-codes)). |

`details.fields` names only the parser container/static path or first mismatch
path; it never includes field values or digests. In particular, missing proof
members use `executionBinding` or `executionBinding.parent`, while a
shape-valid exact mismatch may use `executionBinding.graphId` or the bare
`parent.attemptId`. No broader denial taxonomy is introduced by this contract.

### Non-goals

O2 defines only the immutable launch/correlation core. Its original
non-goals remain true when O2 is considered alone; O3 adds request adoption
without changing the binding's meaning:

- An `executionBinding` alone is not an adoption key and does not make a
  request idempotent. Current bound launch/input therefore also require O3
  metadata; legacy O2-only bound mutations are rejected.
- O2 still defines no lookup-by-binding route.
- No return-or-fence lookup semantics and no cancellation acknowledgement.
- No content-addressed artifact binding and no crash-matrix recovery proofs
  beyond deterministic persistence and restart round-trip.
- No broader structured-denial taxonomy beyond the six error codes above.
- No interpretation of `graphId`/`nodeId`/`attemptId` topology, descendant
  enumeration, or delegation authorization — `callerFamiliarId` is
  correlation metadata only, never a delegation-authority decision.
- No production child/subagent dispatch.

## Psyche request-adoption contract (`v1`)

`psyche.request_adoption.v1` makes Coven durably responsible for a bound
launch or input before its runtime side effect. Adoption means that Coven has
committed immutable evidence and will not automatically execute that request
again. It does **not** mean input delivery, runtime establishment, process
completion, or any terminal outcome succeeded. O3 deliberately reports
delivery as `not_asserted`.

### Closed request shape and byte rules

Adopted requests carry this exact object under `requestAdoption`:

```json
{
  "contract": "psyche.request_adoption.v1",
  "key": "psyche:graph-1/node-1/attempt-1/request-1",
  "requestDigest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
}
```

The object is closed: all three members are required, and any missing,
unknown, or extra member is `request_adoption_invalid`.

| Field | Exact rule |
|---|---|
| `contract` | Must equal `psyche.request_adoption.v1` byte-for-byte. |
| `key` | 1 to 255 ASCII bytes; every byte must match `[A-Za-z0-9._:/-]`. |
| `requestDigest` | Exactly `sha256:` followed by 64 lowercase hexadecimal characters (71 ASCII bytes total). |

Coven performs no trimming, case folding, Unicode normalization, or semantic
interpretation. Accepted values are stored and compared byte-for-byte. Psyche
owns canonical request serialization and digest computation; Coven checks
syntax and equality only. Request adoption is neither authentication nor
content attestation.

For launch, `requestAdoption.requestDigest` must exact-match
`executionBinding.requestDigest`. For input, it identifies the input request
and is independent of the immutable launch digest in `executionBinding`.

### Adopted routes, compatibility, and responses

| Method and path | Required body metadata | First adoption | Exact replay |
|---|---|---|---|
| `POST /api/v1/adopted-sessions` | The normal launch fields plus a complete `psyche.execution_binding.v1` `executionBinding` and the closed `requestAdoption` object. Root/child and familiar correlation remain required. | `201` with the full `SessionRecord`. | `200` with the current persisted `SessionRecord`. |
| `POST /api/v1/sessions/:id/adopted-input` | `data` as a string, the complete exact O2 `executionBinding` proof, and the closed `requestAdoption` object. | `202` with the exact first-adoption shape below. | `200` with the exact replay shape below. |

The first successful adopted-input response is exactly:

```json
{
  "adopted": true,
  "replayed": false,
  "delivery": "not_asserted"
}
```

An exact adopted-input replay is exactly:

```json
{
  "adopted": true,
  "replayed": true,
  "delivery": "not_asserted"
}
```

An adopted-launch replay returns the session's current persisted record without
changing it. It may be `created` during the commit-to-runtime window, `running`
after activation, `idle` after a successful conversational exit, or terminal
(`completed`, `failed`, `killed`, or `orphaned`). Replay neither fabricates a
status nor relaunches.

An exact adopted-input replay returns the `200` replay body above before expiry
or liveness checks. It therefore still returns `200` after
`executionBinding.expiresAt` has elapsed and after the session becomes `idle` or
terminal; it never calls the runtime again.

On an O3 daemon, bound operations cannot bypass adoption:

- `POST /api/v1/sessions` and `POST /api/v1/sessions/:id/input` reject a
  bound request that omits adoption with `400 request_adoption_required` at
  `details.fields: ["requestAdoption"]`, after the route's O2 validation.
  Supplying `requestAdoption` on those legacy bound routes is instead
  `400 request_adoption_invalid` at the same static path.
- Existing unbound launch and input behavior remains compatible when the
  request omits both O2 and O3 metadata. An unbound request that supplies
  `requestAdoption` is `400 request_adoption_invalid` at
  `details.fields: ["executionBinding"]`; it receives no O3 idempotency
  guarantee.
- Bound kill remains on `POST /api/v1/sessions/:id/kill` and still requires
  only its exact O2 proof. Kill is not an O3 adoption operation, and a
  `requestAdoption` member there is `400 request_adoption_invalid` at
  `details.fields: ["requestAdoption"]` before proof or status processing.
- `POST /api/v1/sessions/external` rejects `requestAdoption` with
  `request_adoption_invalid`; Coven cannot adopt a side effect for a runtime
  it does not own. This check precedes the external route's
  `executionBinding` rejection, so request adoption wins when both are present.
- The dedicated route names are a downgrade discriminator. A pre-O3 daemon
  returns its normal unknown-route response; a client must not retry a legacy
  mutation or silently discard adoption metadata.

### Global key and launch-attempt uniqueness

`requestAdoption.key` is globally unique within one Coven store across
operation kinds, sessions, projects, and contract versions. A retained row is
an exact replay only when all identity members match:

- request-adoption contract;
- operation kind (`launch` or `input`);
- request digest;
- complete byte-exact execution binding;
- input session id for input; and
- the complete launch attempt scope for launch.

Reusing a key for a different digest, operation, session, binding, or attempt
is `request_adoption_conflict`; retained identity is never overwritten.

A launch also has a unique five-field attempt scope:

```text
executionBinding.principalRef
executionBinding.projectDigest
executionBinding.graphId
executionBinding.nodeId
executionBinding.attemptId
```

These five byte-exact values are the complete O3 attempt identity.
`requestDigest`, familiar fields, parent fields, and `delegationDigest` are
intentionally excluded: changing them for the same attempt must conflict
rather than create a second session. The same key plus the exact complete
identity is replay. A different key for the same scope conflicts at
`executionBinding.attemptId`; a different `attemptId` under a new key may
create a new session.

Store migration retains a non-replay-addressable launch reservation for every
pre-O3 bound session. Each reservation occupies the same five-field scope.
Duplicate historical scopes fail startup closed; migration never chooses a
winner.

### Request ordering and durable side effects

Replay and retained conflict evidence outrank mutable admission drift.
Structural JSON member/type parsing occurs first, followed by the closed O2
and O3 shapes, contract identities, syntax, exact O2 proof comparison, and
launch digest equality. Filesystem canonicalization, current harness and
familiar availability, parent existence/exact correlation, binding expiry,
maintenance, capacity, handoff fences, and runtime liveness are mutable checks
and do not hide an exact replay or retained conflict. Parent status/liveness is
not an admission check.

For adopted launch:

1. Validate structural O2/O3 data without performing mutable filesystem,
   roster, harness, parent, maintenance, or runtime work.
2. Resolve the global key and five-field scope read-only. Return `200` for an
   exact replay or `409` for conflict.
3. Acquire the process-independent adoption gate for digests of the key and
   attempt scope, then repeat replay/conflict resolution.
4. For a genuinely new request only, run project/cwd, harness, expiry,
   familiar, parent existence/exact-correlation, and maintenance admission.
5. In an `IMMEDIATE` transaction, repeat authoritative replay/conflict
   resolution, revalidate the same child-parent existence/correlation, and
   commit the new `created` `SessionRecord` and launch adoption together.
6. Only after commit, invoke the runtime.

For adopted input, the daemon first looks up the target session, parses O2,
O3, and `data`, and exact-matches the O2 proof. It then resolves the key,
acquires the key adoption gate, and repeats resolution. Only a genuinely new
input proceeds through expiry, liveness, event-capacity, and handoff checks.
An `IMMEDIATE` transaction repeats resolution and commits the input lease and
adoption together. Runtime input and event persistence happen only after that
commit.

The authoritative replay/conflict check is therefore repeated after gate
acquisition and again in the committing transaction. A waiter cannot return a
mutable-admission error after another request wins and commits. Exact replay
may return after expiry, familiar removal, project/cwd or harness drift,
maintenance changes, or an `idle`/terminal transition because it performs no
new side effect. Store corruption is an internal error, never an
absent-adoption fallback.

### Lifecycle, ambiguity, and retention

An adopted launch transaction commits both the `created` session and adoption
before runtime work. Immediately after cancellation ownership registration and
before initial stream or piped prompt delivery, the runtime invokes its
ownership callback exactly once to compare-and-set `created -> running`. The
daemon exit writer may instead move `created` or `running` to the authoritative
persisted exit status: a successful
conversation-grouped row (`conversation_id` present) becomes nonterminal
`idle`, a successful ungrouped row becomes terminal `completed`, and a failed
exit becomes terminal `failed`. If that status wins before activation, the
later `created -> running` compare-and-set returns false and must not overwrite
it; a false compare-and-set is not a persistence error. Existing authoritative
terminal states such as `killed` or `orphaned` are likewise not rewritten by
that activation CAS. Generic stale-created recovery excludes every session
with a launch adoption or historical attempt reservation.

If runtime establishment returns a definitive failure after that atomic
commit, the request handler conditionally compare-and-sets
`created -> failed`. An authoritative `idle` or terminal status that already
won is not overwritten. The synchronous response remains `500 launch_failed`
with the post-adoption ambiguity marker, and exact replay returns the row's
current stored status—`created`, `running`, `idle`, or terminal—without
relaunching. If persisting the `failed` transition itself fails, the session
and adoption remain retained but the lifecycle state remains ambiguous; replay
still returns whatever status is stored and performs no runtime work.

The interval after adoption commit and before established runtime ownership is
intentionally visible as `created`. Once cancellation ownership is registered,
`running` publication precedes initial prompt delivery. If that publication
fails, the response is post-adoption ambiguity and replay never relaunches; O3
does not add O4 recovery behavior. It retains the evidence for O4
lookup/fencing and O7 reconciliation and performs no automatic redispatch.

Request-adoption rows are immutable and append-only. They survive normal
session status updates, archive, summon, event retention, and daemon restart.
Sessions with any adopted or historical reserved evidence cannot be
sacrificed. O3 defines no expiry or release mechanism for that evidence.

Only a synchronous HTTP failure returned after adoption commits receives the
concrete post-adoption code with `error.details` set exactly to:

```json
{
  "adopted": true,
  "delivery": "not_asserted"
}
```

That marker means the caller must not interpret the failure as safe
non-adoption. Exact replay reports the retained adoption and never invokes the
runtime again; it makes no delivery or completion claim, and O3 has no
automatic redispatch path. Asynchronous output, exit-event, or authoritative
exit-status persistence can fail after an HTTP response has already returned.
Such failures are logged while the session/adoption evidence remains retained;
they cannot retroactively add this marker to, or otherwise update, the
completed response.

### Metadata isolation and privacy

`executionBinding` and `requestAdoption` are consumed by the API layer. They
are stripped before runtime launch/input, input-capacity accounting, and
persisted event payload construction. Input event correlation uses an
internal nullable SQL column named `request_adoption_id`; that identifier is
never serialized in the public `EventRecord`, event payload, or harness
input. No public adoption-record response object or internal ledger id is
exposed.

O3 errors use static field paths only. The mapping is:

| Condition | `error.details.fields` |
|---|---|
| Missing adoption on an adopted route or legacy bound launch/input | `["requestAdoption"]` |
| Non-object adoption or an object with a missing/extra member | `["requestAdoption"]` |
| Malformed/non-string contract or unsupported contract literal | `["requestAdoption.contract"]` |
| Malformed key or global key-identity conflict | `["requestAdoption.key"]` |
| Malformed digest or launch/O2 digest mismatch | `["requestAdoption.requestDigest"]` |
| Different key already owns the same five-field launch scope | `["executionBinding.attemptId"]` |
| Adoption on an unbound launch/input relationship, including a legacy unbound route | `["executionBinding"]` |
| Adoption on a legacy bound launch/input, kill, or external registration | `["requestAdoption"]` |

Messages and details never disclose an adoption key, digest, binding value,
input data, or a session id learned from the adoption ledger. Existing
non-adoption errors may still echo a caller-supplied route session id as
documented; O3 never turns retained private ledger data into an error oracle.
Adoption-gate filenames and diagnostics likewise use only cryptographic
digests, never caller values.

### O3 error matrix

The adopted routes also return the generic and O2 errors documented above.
The complete O3 adoption/phase-specific surface is:

| Code | Status | Phase and condition | Exact message and details |
|---|---:|---|---|
| `request_adoption_required` | 400 | Pre-adoption: an adopted route omitted `requestAdoption`, or a bound launch/input attempted the legacy route without it. | `Bound operation requires requestAdoption.` with `{"fields":["requestAdoption"]}`. |
| `request_adoption_invalid` | 400 | Pre-adoption: non-object, missing/extra member, malformed contract/key/digest, invalid cross-field use, adoption without binding, launch digest mismatch, or adoption at a kill/external/legacy location. | `Request adoption is invalid.` with the static `fields` path above. |
| `request_adoption_unsupported` | 400 | Pre-adoption: `requestAdoption.contract` is not `psyche.request_adoption.v1`. | `Request adoption is invalid.` with `{"fields":["requestAdoption.contract"]}`. |
| `request_adoption_conflict` | 409 | Pre-side-effect: a global key or launch attempt scope is retained under a non-identical identity. | `Request adoption conflicts with retained evidence.` with `{"fields":["requestAdoption.key"]}` or `{"fields":["executionBinding.attemptId"]}`. |
| `event_preflight_failed` | 500 | Pre-adoption input: event-writer capacity could not be checked. | `Input event capacity could not be checked.`; details are omitted. |
| `launch_failed` | 500 | Post-adoption launch: runtime establishment failed; the `created -> running` status update returned a persistence error; or the committed session could not be reread. A false activation CAS because `idle` or a terminal status already won is successful preservation, not this error. | Respectively `Session runtime launch failed after adoption.`, `Session runtime status could not be persisted after adoption.`, or `Session state could not be read after adoption.`; details are exactly `{"adopted":true,"delivery":"not_asserted"}`. |
| `session_not_live` | 409 | Pre-adoption input if the stored status is not live, or post-adoption if the runtime reports not-live after adoption. | Before commit: `Session is not live.` with `{"sessionId":"<route id>"}`. After commit: `Session runtime was not live after input adoption.` with the marker-only adopted details. |
| `send_input_failed` | 500 | Post-adoption input: the runtime input call failed for a reason other than the typed not-live condition. | `Session runtime input failed after adoption.` with the marker-only adopted details. |
| `input_coordination_failed` | 500 | Post-adoption input: session input coordination failed. | `Session input coordination failed after adoption.` with the marker-only adopted details. |
| `event_persistence_failed` | 500 | Post-adoption input: synchronous input-event persistence failed. | `Session input event persistence failed after adoption.` with the marker-only adopted details. |
| `input_lease_release_failed` | 500 | Post-adoption input: runtime/event work returned successfully but lease release failed. | `Session input lease could not be released after adoption.` with the marker-only adopted details. |

New adopted input may also fail before commit with `413 input_too_large`
(`Input payload exceeds the daemon event writer capacity.`) or
`409 session_handoff_active`
(`Session input is fenced by a committed handoff takeover.`); each carries
`{"sessionId":"<route id>"}`. These are ordinary admission failures, not
post-adoption markers.

Decoding and structural member/type errors precede O2/O3 semantic validation.
For a structurally valid adopted request, exact proof, replay, and conflict
resolution precede mutable expiry, roster, parent existence/exact correlation,
runtime liveness, maintenance, capacity, and handoff checks. Parent status is
not inspected. A genuinely new request still must pass every applicable
mutable admission check before adoption commits; exact replay performs none of
those checks.

### Health negotiation and fail-closed clients

`GET /api/v1/health` advertises accepted adoption contracts additively:

```json
{
  "apiVersion": "coven.daemon.v1",
  "capabilities": {
    "executionBindingContracts": ["psyche.execution_binding.v1"],
    "requestAdoptionContracts": ["psyche.request_adoption.v1"]
  }
}
```

Before every adopted launch or input, the bundled client completes health
negotiation in a fixed three-step order. First it requires `health.apiVersion`
to be the exact string `coven.daemon.v1`.
Second it requires `health.ok === true`.
Only after both checks pass does it require
`health.capabilities.requestAdoptionContracts` to be an array containing the
exact `psyche.request_adoption.v1` string.
Missing, null, false, and non-boolean `health.ok` values all fail locally.
Any health transport, API-version, health-ok, or capability failure sends zero
POST requests and never falls back to a legacy mutation. That O3 capability
advertises the composite adopted-route contract; the client does not independently gate
these adopted methods on `executionBindingContracts`. It
does not replace proof: every adopted request must still carry a complete,
exact O2 `executionBinding` proof, which the Rust authority validates along
with all per-operation admission checks. Capabilities advertise availability;
they never grant permission or prove a request.

### O3 boundaries

O3 provides durable adoption and exact replay. Recovery requires the separately negotiated O4 contract below. Neither contract authorizes automatic redispatch.

## Psyche adoption resolution contract (`v1`)

O4 resolves an exact request or excludes its future admission. All five routes require same-user owner-local IPC and the versioned path. A known binding, key, receipt or health result grants no access. Do not log request bodies, response data, opaque selectors or cursors.

| Method and path | Success | Purpose |
|---|---|---|
| `POST /api/v1/adoption-resolution/adopted-sessions` | 201 first, 200 replay | Adopted launch with a required pin. |
| `POST /api/v1/adoption-resolution/sessions/:id/adopted-input` | 202 first, 200 replay | Adopted input with a required pin. |
| `POST /api/v1/adoption-resolution/lookup` | 200 | Read one exact retained disposition without dispatch. |
| `POST /api/v1/adoption-resolution/return-or-fence` | 200 | Return retained evidence or commit a permanent exclusion. |
| `POST /api/v1/adoption-resolution/query` | 200 | Discover retained launch identities within an exact immutable scope. |

### Negotiate before dispatch

Check `GET /api/v1/health` for exact `apiVersion` first, then boolean `ok`, then exact membership in all three contract arrays, a canonical authority UUID and indefinite retention. The following projection omits unrelated health fields.

#### Ready negotiation

```json
{
  "apiVersion": "coven.daemon.v1",
  "ok": true,
  "capabilities": {
    "executionBindingContracts": [
      "psyche.execution_binding.v1"
    ],
    "requestAdoptionContracts": [
      "psyche.request_adoption.v1"
    ],
    "adoptionResolutionContracts": [
      "psyche.adoption_resolution.v1"
    ],
    "adoptionResolutionAuthorityId": "11111111-1111-4111-8111-111111111111",
    "adoptionResolutionRetention": "indefinite"
  }
}
```

Persist that exact id with the durable request intent before the first execution POST. The OpenClaw client's `negotiateAdoptionResolution` awaits the caller's persistence callback. Use `launchResolvedSession` and `sendResolvedInput` with the saved pin. Each execution body is the existing O3 body plus a required top-level `expectedAuthorityId`. Its success shape is unchanged. Never resample the id after uncertainty, never substitute a legacy path and never retrofit a pin to settle an earlier O3 request. A persistence error or failed negotiation sends zero mutations.

### Pinned execution examples

The following examples use a fresh launch and one input to its returned session. Both routes use the O3 [adopted request and replay rules](#adopted-routes-compatibility-and-responses). The launch returns the current session record on first admission and replay. The request metadata uses camel case and the stored session uses snake case.

#### Pinned launch request

```json
{
  "projectRoot": "/workspace",
  "harness": "codex",
  "familiarId": "familiar-1",
  "prompt": "synthetic",
  "expectedAuthorityId": "11111111-1111-4111-8111-111111111111",
  "executionBinding": {
    "contract": "psyche.execution_binding.v1",
    "principalRef": "principal",
    "familiarId": "familiar-1",
    "familiarSnapshotDigest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "projectDigest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "graphId": "graph",
    "nodeId": "root",
    "attemptId": "attempt",
    "requestDigest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
    "policyRevision": "policy:1",
    "expiresAt": "2099-01-01T00:00:00Z",
    "parent": null,
    "delegationDigest": null
  },
  "requestAdoption": {
    "contract": "psyche.request_adoption.v1",
    "key": "root",
    "requestDigest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
  }
}
```

#### Pinned launch response

```json
{
  "id": "22222222-2222-4222-8222-222222222222",
  "project_root": "/workspace",
  "harness": "codex",
  "title": "synthetic",
  "status": "running",
  "exit_code": null,
  "archived_at": null,
  "created_at": "2026-11-05T12:00:00Z",
  "updated_at": "2026-11-05T12:00:01Z",
  "conversation_id": null,
  "familiar_id": "familiar-1",
  "execution_binding": {
    "contract": "psyche.execution_binding.v1",
    "principalRef": "principal",
    "familiarId": "familiar-1",
    "familiarSnapshotDigest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "projectDigest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "graphId": "graph",
    "nodeId": "root",
    "attemptId": "attempt",
    "requestDigest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
    "policyRevision": "policy:1",
    "expiresAt": "2099-01-01T00:00:00Z",
    "parent": null,
    "delegationDigest": null
  },
  "labels": [],
  "visibility": "private",
  "external": false,
  "transcript_path": null
}
```

Send the next request to `POST /api/v1/adoption-resolution/sessions/22222222-2222-4222-8222-222222222222/adopted-input`. Replay changes only `replayed` to true and returns HTTP 200.

#### Pinned input request

```json
{
  "data": "synthetic\n",
  "expectedAuthorityId": "11111111-1111-4111-8111-111111111111",
  "executionBinding": {
    "contract": "psyche.execution_binding.v1",
    "principalRef": "principal",
    "familiarId": "familiar-1",
    "familiarSnapshotDigest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "projectDigest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "graphId": "graph",
    "nodeId": "root",
    "attemptId": "attempt",
    "requestDigest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
    "policyRevision": "policy:1",
    "expiresAt": "2099-01-01T00:00:00Z",
    "parent": null,
    "delegationDigest": null
  },
  "requestAdoption": {
    "contract": "psyche.request_adoption.v1",
    "key": "input-1",
    "requestDigest": "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
  }
}
```

#### Pinned input response

```json
{
  "adopted": true,
  "replayed": false,
  "delivery": "not_asserted"
}
```

### Exact lookup and exclusion

Use the same closed body for lookup and return-or-fence. Reject duplicates at every level, unknown fields and invalid versions. O2 and O3 syntax and byte equality still apply. Expired bindings can identify historical evidence without admitting new work. For launch, require null `sessionId` and equal O2/O3 request digests. For input, set `operation` to `input`, supply the bound session's canonical UUID and use the input's independent digest.

#### Exact request

```json
{
  "contract": "psyche.adoption_resolution.v1",
  "expectedAuthorityId": "11111111-1111-4111-8111-111111111111",
  "operation": "launch",
  "sessionId": null,
  "executionBinding": {
    "contract": "psyche.execution_binding.v1",
    "principalRef": "principal",
    "familiarId": "familiar-1",
    "familiarSnapshotDigest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "projectDigest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "graphId": "graph",
    "nodeId": "root",
    "attemptId": "attempt",
    "requestDigest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
    "policyRevision": "policy:1",
    "expiresAt": "2099-01-01T00:00:00Z",
    "parent": null,
    "delegationDigest": null
  },
  "requestAdoption": {
    "contract": "psyche.request_adoption.v1",
    "key": "root",
    "requestDigest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
  }
}
```

These examples show mutually exclusive outcomes. A healthy empty lookup returns `unknown`. A successful return-or-fence always yields `adopted` or `proven-not-adopted`. Keep the request blocked. A retained adoption proves admission only. A launch may still start while its status is `created`. A retained fence proves exclusion only in the pinned authority lineage.

#### Unknown response

```json
{
  "ok": true,
  "data": {
    "contract": "psyche.adoption_resolution.v1",
    "authorityId": "11111111-1111-4111-8111-111111111111",
    "disposition": "unknown",
    "adoption": null,
    "fence": null
  }
}
```

#### Adopted response

```json
{
  "ok": true,
  "data": {
    "contract": "psyche.adoption_resolution.v1",
    "authorityId": "11111111-1111-4111-8111-111111111111",
    "disposition": "adopted",
    "adoption": {
      "operation": "launch",
      "sessionId": "22222222-2222-4222-8222-222222222222",
      "adoptedAt": "2026-11-05T12:00:00Z",
      "sessionStatus": "created",
      "delivery": "not_asserted"
    },
    "fence": null
  }
}
```

#### Excluded response

```json
{
  "ok": true,
  "data": {
    "contract": "psyche.adoption_resolution.v1",
    "authorityId": "11111111-1111-4111-8111-111111111111",
    "disposition": "proven-not-adopted",
    "adoption": null,
    "fence": {
      "id": "33333333-3333-4333-8333-333333333333",
      "committedAt": "2026-11-05T12:00:00Z",
      "scope": "request-and-attempt"
    }
  }
}
```

An exact adoption wins without runtime invocation. A changed identity conflicts. An existing exclusion returns the same receipt. Otherwise return-or-fence serializes admission on the O3 key and, for launch, the exact principal/project/graph/node/attempt scope. The final transaction rechecks authority and retained evidence before inserting a fence. Store constraints cover both O3 and O4 writes. A different key cannot bypass an excluded launch attempt. Input requires the exact existing session binding and excludes only the original key with scope `request`. Renaming an input never resolves an uncertain delivery.

A successful fence acknowledgement follows durable commit and the checked filesystem barrier. A lost reply or failed barrier can leave committed evidence. Repeat exact recovery against the original id to repeat the barrier. Store failures never prove absence. Never infer execution containment, terminality, cancellation acknowledgement or permission to replace work from an admission receipt.

### Discover launches

#### Discovery request

```json
{
  "contract": "psyche.adoption_resolution.v1",
  "expectedAuthorityId": "11111111-1111-4111-8111-111111111111",
  "selector": {
    "principalRef": "principal",
    "projectDigest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    "graphId": "graph",
    "parentSessionId": null
  },
  "limit": 1,
  "cursor": null
}
```

#### Discovery response

```json
{
  "ok": true,
  "data": {
    "contract": "psyche.adoption_resolution.v1",
    "authorityId": "11111111-1111-4111-8111-111111111111",
    "items": [
      {
        "executionBinding": {
          "contract": "psyche.execution_binding.v1",
          "principalRef": "principal",
          "familiarId": "familiar-1",
          "familiarSnapshotDigest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
          "projectDigest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
          "graphId": "graph",
          "nodeId": "root",
          "attemptId": "attempt",
          "requestDigest": "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
          "policyRevision": "policy:1",
          "expiresAt": "2099-01-01T00:00:00Z",
          "parent": null,
          "delegationDigest": null
        },
        "requestAdoption": null,
        "disposition": "unknown",
        "adoption": null,
        "fence": null
      }
    ],
    "nextCursor": null
  }
}
```

Require the exact principal, project digest and graph id. A null parent includes every launch in scope. A parent UUID restricts results to direct children with that immutable parent session id. Each item contains exactly the binding, request adoption and the same three disposition/evidence fields. The historical reservation above has no recoverable key. Known launch adoptions and fences carry the complete O3 request object. Input operations and unbound sessions never appear.

Use an integer limit of 1–100. Start with a null cursor, follow `nextCursor` under the same selector and authority until null, and restart to see entries beyond the original high-water mark. The cursor authenticates the authority, selector, high-water and sequence position. Status reflects each page's snapshot. Empty pages never prove non-adoption. Psyche owns coordinator liveness and keeps unresolved routes blocked.

### O4 denials

Each refusal has `ok: false` and an `error` object containing `code`, `message` and `details`. A field refusal uses `{"fields":["<static path>"]}`. No submitted or retained values enter diagnostics. Existing execution admission and transport requirements still apply.

| HTTP | Code | Static message | Details |
|---|---|---|---|
| 400 | `adoption_resolution_invalid` | Adoption resolution request is invalid. | Static field path |
| 400 | `adoption_resolution_unsupported` | Adoption resolution contract is unsupported. | `contract`, `executionBinding.contract` or `requestAdoption.contract` |
| 403 | `forbidden` | Adoption resolution is not permitted. | null |
| 409 | `execution_binding_mismatch` | Execution binding does not match the stored session. | First differing O2 field path |
| 409 | `adoption_resolution_conflict` | Adoption resolution identity conflicts with retained evidence. | `requestAdoption.key` or `executionBinding.attemptId` |
| 409 | `request_adoption_fenced` | Request admission is durably fenced. | null |
| 409 | `adoption_resolution_unknown` | Adoption resolution remains unresolved. | null |
| 409 | `adoption_resolution_authority_lost` | Adoption resolution authority continuity is unavailable. | null |
| 503 | `adoption_resolution_busy` | Adoption resolution is temporarily unavailable. | null |
| 500 | `adoption_resolution_store_error` | Adoption resolution evidence could not be read or committed. | null |

### Continuity and retention

Retain adoptions, reservations, exclusions, authority metadata and discovery entries indefinitely across restart, archive, summon and event pruning. No evidence release, expiry or pruning is supported. Maintain one authoritative writer lineage. Stop older writers and reconcile outstanding work before migration. The writer-format check blocks older adoption writes but cannot contain a process already past commit. Any preexisting O3 row, including an unkeyed historical reservation alone, permanently withholds O4 readiness for the migrated store. The stored evidence and discovery index survive, but no public O4 read or mutation can resolve that lineage. Restart and owner reconciliation do not clear this quarantine.

Migration validates retained identities before publishing the new authority. An invalid binding, a missing session or a disagreement between the adoption and the session stops initialization. Preserve the original database and WAL for owner investigation. No automatic repair, deletion or replacement is attempted.

A copied id cannot detect rollback, lost WAL or a writable fork. Before starting any restored or copied store, isolate it and place an `adoption-resolution.quarantine` marker in its Coven home. Keep outstanding routes blocked for explicit owner reconciliation. Never use matching copied ids to clear uncertainty. Mixed-version operation, writable clones and downgrade are unsupported.

O5 cancellation, O6 artifact binding, complete O7 crash recovery and the full O8 denial profile remain separate. O4 grants no delegation authority, identity rebind, graph traversal or production child dispatch.

## Event record shape and cursor pagination (`v1`)

`GET /api/v1/events` returns a paginated envelope with monotonic `seq` cursors. `GET /api/v1/sessions/:id/events` is the session-scoped alias with the same response shape and cursor query parameters except that `sessionId` comes from the path.

### Query parameters

| Parameter     | Required | Description                                             |
|---------------|----------|---------------------------------------------------------|
| `sessionId`   | Yes      | Session to fetch events for.                           |
| `afterSeq`    | No       | Return only events with `seq > afterSeq` (preferred).  |
| `afterEventId`| No       | Compatibility cursor — resolves to a sequence position.|
| `limit`       | No       | Maximum number of events to return (daemon-enforced, max 1000). |

When `limit` is omitted, the daemon returns every remaining event that fits in
one transport response; it does not apply an implicit 1000-event page. If the
complete response would exceed the transport body limit, the request fails
with `event_response_too_large` instead of silently returning a partial page.

### Response envelope

```json
{
  "events": [
    {
      "seq": 42,
      "id": "event-uuid-a",
      "session_id": "session-uuid",
      "kind": "output_truncated",
      "payload_json": "{\"droppedEvents\":3,\"droppedBytes\":128}",
      "created_at": "2026-05-09T06:43:09Z"
    },
    {
      "seq": 43,
      "id": "event-uuid-b",
      "session_id": "session-uuid",
      "kind": "output",
      "payload_json": "{\"data\":\"hello\"}",
      "created_at": "2026-05-09T06:43:10Z"
    }
  ],
  "nextCursor": {
    "afterSeq": 43
  },
  "hasMore": false
}
```

`nextCursor` is `null` when there are no events. `hasMore` is `true` when a `limit` was applied and more events may exist.

`payload_json` is the redacted preview payload used by clients. Raw sensitive artifacts are never included in this envelope. `output_truncated` is additive and ordered: it appears in the session event stream before the next accepted event for the same session, and it uses `{"droppedEvents": <u64>, "droppedBytes": <u64>}` with `droppedBytes` counting rejected UTF-8 payload bytes only.

Adjacent accepted output callbacks for the same session may coalesce into one `output` event, and that event's `created_at` is the first accepted callback timestamp.

## Log preview shape (`v1`)

`GET /api/v1/sessions/:id/log` currently returns the full redacted log preview for the session as an unbounded array:

```json
[
  {
    "ts": "2026-05-09T06:43:10Z",
    "level": "info",
    "message": "> hello"
  }
]
```

## Travel mode profile and delta shapes (`v1`)

Travel mode lets a same-user local client export a bounded, read-only working profile for laptop/offline work and later reconcile appended results back into the hub store. It is additive to sessions/events: uploaded offline events are persisted as ordinary redacted event-log entries on a reconciliation session.

### `POST /api/v1/travel/profiles`

Request:

```json
{
  "familiarId": "sage",
  "workspaceId": "workspace-1",
  "expiresInSeconds": 604800,
  "staleAfterSeconds": 172800
}
```

`familiarId` is required. `workspaceId` defaults to `"default"`. Expiry values must be positive when supplied; defaults are 7 days for `expiresInSeconds` and 2 days for `staleAfterSeconds`, capped at the expiry.

Response `201`:

```json
{
  "profileId": "travel_...",
  "version": "0.1",
  "generatedAt": "2026-07-04T12:00:00Z",
  "expiresAt": "2026-07-11T12:00:00Z",
  "staleAfter": "2026-07-06T12:00:00Z",
  "sourceHub": {
    "hubId": "hub_...",
    "displayName": "Coven hub"
  },
  "scope": {
    "familiarId": "sage",
    "workspaceId": "workspace-1"
  },
  "sourceRevision": {
    "memoryRevision": "mem_...",
    "loopRevision": "loop_..."
  },
  "permissions": {
    "mode": "travel-read-only",
    "allowedLocalAgents": ["lightweight"],
    "allowMemoryOverwrite": false,
    "allowHeavyweightLocalWork": false
  },
  "encoding": "gzip+base64",
  "contentHash": "sha256:...",
  "profileBlob": "..."
}
```

The daemon also writes a gzip profile artifact under `<covenHome>/travel/profiles/` and marks it read-only. The profile payload may include familiar memory context for the requested familiar; clients must treat it as a snapshot, not a write target.

### `POST /api/v1/travel/deltas`

Request:

```json
{
  "profileId": "travel_...",
  "sourceHubId": "hub_...",
  "sourceRevision": {
    "memoryRevision": "mem_...",
    "loopRevision": "loop_..."
  },
  "clientId": "laptop-1",
  "events": [
    { "id": "local-event-1", "kind": "assistant", "text": "offline result" }
  ],
  "artifacts": [
    { "id": "artifact-1", "kind": "summary" }
  ],
  "proposedMemoryAdditions": [
    { "path": "MEMORY.md", "text": "append this" }
  ]
}
```

`profileId`, `sourceHubId`, and `clientId` are required. Query `state` may be `handoff_pending`, `syncing_delta`, or `hub_resumed`; omitted state defaults to `hub_resumed`. Query `defer=1` is a compatibility alias for `state=handoff_pending`.

Response `202`:

```json
{
  "deltaId": "delta_...",
  "state": "hub_resumed",
  "acceptedEvents": 1,
  "acceptedArtifacts": 1,
  "memoryReviewState": "queued",
  "canonicalMemoryOverwriteApplied": false,
  "reconciliationSessionId": "travel-delta_...",
  "hubRevision": {
    "memoryRevision": "mem_...",
    "loopRevision": "loop_..."
  }
}
```

The daemon appends offline events as `travel.offline_event` and offline artifacts as `travel.offline_artifact` entries on the reconciliation session. Proposed memory additions are queued for review; canonical memory overwrite is never applied by this endpoint.

### `GET /api/v1/travel/state`

Query parameters:

| Parameter   | Required | Description                                      |
|-------------|----------|--------------------------------------------------|
| `clientId`  | Yes      | Client whose latest travel delta state is read. |
| `profileId` | No      | Profile to evaluate before any delta exists.    |

Response `200`:

```json
{
  "state": "travel_local",
  "profileId": "travel_...",
  "pendingDeltaBytes": 0,
  "lastSyncError": null,
  "hubReachable": false,
  "profileFreshness": "fresh",
  "travelExecutionAllowed": true,
  "validStates": [
    "hub_active",
    "travel_local",
    "travel_stale",
    "handoff_pending",
    "syncing_delta",
    "hub_resumed"
  ]
}
```

`profileFreshness` is `fresh`, `stale`, `expired`, `none`, or `unknown`. Expired profiles return `travelExecutionAllowed: false`; local clients should fail closed when that flag is false.

## Scheduler decision and recovery shapes (`v1`)

The scheduler routes multi-host work across local laptop, stationary, hub, and compute executor roles. Decisions are stored so clients can inspect prior routing and recover loop state after daemon restart.

### `POST /api/v1/scheduler/decisions`

Request:

```json
{
  "jobId": "job-gpu-loop",
  "requiredCapabilities": ["gpu", "long-running-loop"],
  "taskWeight": "heavyweight",
  "travelState": "hub_active",
  "allowHeavyweightLocalWork": false,
  "nodes": [
    {
      "nodeId": "node-compute-idle",
      "role": "compute_executor",
      "available": true,
      "capabilities": ["gpu", "long-running-loop"],
      "queuePressure": 1
    }
  ]
}
```

Response `201`:

```json
{
  "decisionId": "sched_...",
  "jobId": "job-gpu-loop",
  "target": {
    "role": "compute_executor",
    "nodeId": "node-compute-idle"
  },
  "reason": "compute_executor has required capability set and low queue pressure",
  "inputs": {
    "requiredCapabilities": ["gpu", "long-running-loop"],
    "queuePressure": "low",
    "travelState": "hub_active",
    "taskWeight": "heavyweight",
    "nodesSource": "request_snapshot"
  },
  "createdAt": "2026-07-04T12:00:00Z"
}
```

The daemon filters unavailable nodes, required capability misses, low-battery `laptop_local` nodes during travel, and heavyweight laptop-local work while `travelState` is `travel_local` or `travel_stale` unless explicitly allowed.

`nodes` is optional. When it is omitted or empty, candidates are loaded from the persistent hub node registry instead (`inputs.nodesSource` is `"hub_registry"`); supplying a `nodes` snapshot keeps the request fully deterministic for failure simulations. An empty snapshot with an empty registry returns `409 no_scheduler_target`.

### `GET /api/v1/scheduler/decisions/:id`

Returns the same shape as `POST /api/v1/scheduler/decisions` for a persisted decision, or `404 scheduler_decision_not_found`.

### `POST /api/v1/scheduler/redispatch`

Request:

```json
{
  "loopId": "loop-gpu",
  "jobId": "job-gpu-loop",
  "currentNodeId": "compute-primary",
  "requiredCapabilities": ["gpu", "long-running-loop"],
  "loopResumable": true,
  "nodes": [
    {
      "nodeId": "compute-primary",
      "role": "compute_executor",
      "available": false,
      "capabilities": ["gpu", "long-running-loop"],
      "queuePressure": 3,
      "queuedJobIds": ["job-gpu-loop"]
    },
    {
      "nodeId": "compute-fallback",
      "role": "compute_executor",
      "available": true,
      "capabilities": ["gpu", "long-running-loop"],
      "queuePressure": 1
    }
  ]
}
```

Response `202`:

```json
{
  "decisionId": "sched_...",
  "state": "redispatched",
  "loopId": "loop-gpu",
  "jobId": "job-gpu-loop",
  "target": {
    "role": "compute_executor",
    "nodeId": "compute-fallback"
  },
  "reason": "compute-primary went offline; redispatched resumable loop to compute-fallback",
  "preservedSubqueue": {
    "nodeId": "compute-primary",
    "jobIds": ["job-gpu-loop"]
  },
  "nodeAvailability": [
    {
      "nodeId": "compute-primary",
      "role": "compute_executor",
      "available": false,
      "queuePressure": "medium"
    }
  ],
  "hubJobSynced": true,
  "createdAt": "2026-07-04T12:00:00Z"
}
```

If the loop is not resumable or no alternate node matches, `state` is `paused` and `target` is `{ "role": "paused", "nodeId": null }`. In both cases, the failed node subqueue is preserved.

`nodes` is optional. When omitted or empty, both the failed node and the redispatch candidates are resolved from the persistent hub node registry, with subqueue contents taken from the persistent per-executor queues (`inputs.nodesSource` on the persisted decision is `"hub_registry"`). If `currentNodeId` is not in the registry either, the call fails with `400 invalid_request`.

`hubJobSynced` reports whether the job is tracked in the hub's persistent global queue. When `true`, the redispatch also updated hub state so the outcome is visible at `GET /api/v1/hub/jobs/:jobId` and `GET /api/v1/hub/status`:

- `redispatched` — the job becomes `assigned` to the new node, the routing table points at it, and both nodes' subqueues are rebuilt.
- `paused` — the job becomes `held` on its current node without leaving that node's subqueue.

Snapshot-only jobs (not enqueued via `POST /api/v1/hub/jobs`) leave hub state untouched (`hubJobSynced: false`), which keeps deterministic failure-simulation fixtures independent of the registry.

### `GET /api/v1/scheduler/loops/:loopId`

Returns the persisted redispatch/pause state with the same fields as `POST /api/v1/scheduler/redispatch`, plus `updatedAt`, or `404 scheduler_loop_not_found`.

## Hub control-plane shapes (`v1`)

The hub control plane is the durable multi-host state described in `specs/coven-multi-host-daemon`: a persistent node registry, a routing table, a global job queue, and per-executor subqueues. All hub state persists in the daemon SQLite store and reloads after a daemon restart. Hub job assignment routes against the persistent registry; the `POST /api/v1/scheduler/*` routes also fall back to the registry whenever a request omits its `nodes` snapshot.

### `POST /api/v1/hub/nodes`

Registers a node or re-registers an existing one (updating role, transport, capabilities, and availability). Returns `201` for a new node and `200` for a re-registration.

Request:

```json
{
  "nodeId": "compute-primary",
  "role": "compute_executor",
  "transport": "ssh",
  "transportConfig": {
    "kind": "ssh",
    "host": "compute-primary.internal",
    "user": "coven",
    "port": 22,
    "identityFile": "/var/lib/coven/keys/id_ed25519"
  },
  "capabilities": ["gpu", "long-running-loop"],
  "available": true
}
```

Response:

```json
{
  "nodeId": "compute-primary",
  "role": "compute_executor",
  "transport": "ssh",
  "transportConfig": { "kind": "ssh", "host": "compute-primary.internal", "user": "coven", "port": 22, "identityFile": "/var/lib/coven/keys/id_ed25519" },
  "capabilities": ["gpu", "long-running-loop"],
  "available": true,
  "queuePressure": 0,
  "lastHealthAt": "2026-07-06T12:00:00Z",
  "lastError": null,
  "registeredAt": "2026-07-06T12:00:00Z",
  "updatedAt": "2026-07-06T12:00:00Z"
}
```

`transport` defaults to `"ssh"`. `queuePressure` is hub-computed from the node's persistent subqueue and cannot be set by the caller. `transportConfig` is the structured hub-outbound dispatch link (`kind: "ssh"` or `kind: "local"` for private-network/same-host process dispatch); it is validated at registration, required before the hub can poll or dispatch to the node, and preserved when a re-registration omits it.

### `GET /api/v1/hub/nodes` and `GET /api/v1/hub/nodes/:nodeId`

List all registered nodes (`{ "nodes": [ ... ] }`) or fetch one node record. Unknown ids return `404 node_not_found`.

### `POST /api/v1/hub/nodes/:nodeId/health`

Records an executor health report and updates `lastHealthAt`:

```json
{
  "available": false,
  "capabilities": ["gpu", "long-running-loop"]
}
```

Availability transitions move the node's jobs between `assigned` and `held` without removing them from the node's persistent subqueue:

- `available: false` — every `assigned` job on the node becomes `held`; the subqueue and loop ids are preserved.
- `available: true` — every `held` job on the node returns to `assigned`.

Response:

```json
{
  "node": { "nodeId": "compute-primary", "available": false, "queuePressure": 1 },
  "heldSubqueue": { "nodeId": "compute-primary", "jobIds": ["job_01J..."] },
  "transitionedJobs": { "from": "assigned", "to": "held", "jobIds": ["job_01J..."] }
}
```

### `POST /api/v1/hub/nodes/:nodeId/poll`

Hub-initiated availability poll for the stateless executor protocol (`coven.executor.v1`). The hub connects **outbound** over the node's registered `transportConfig` (SSH batch mode with pinned host keys, or a local/private-network process launch), runs `coven executor probe`, and records the advertised capabilities plus last-known availability. Executors never push registration or heartbeats to the hub.

The response always returns `200` with the poll outcome; failures are recorded on the node (`available: false`, `lastError`), never fatal:

```json
{
  "nodeId": "compute-primary",
  "ok": true,
  "probe": {
    "protocolVersion": "coven.executor.v1",
    "role": "compute_executor",
    "capabilities": ["shell", "gpu"],
    "available": true,
    "queuePressure": 0,
    "covenVersion": "0.0.0",
    "probedAt": "2026-07-06T12:00:00Z"
  },
  "heldSubqueue": { "nodeId": "compute-primary", "jobIds": [] },
  "node": { "nodeId": "compute-primary", "available": true }
}
```

Availability transitions from a poll move the node's jobs between `assigned` and `held` exactly like a health report. A probe that advertises a role different from the registered one fails closed (`ok: false`, node unavailable). Nodes registered without a `transportConfig` return `409 node_transport_not_configured`.

### `POST /api/v1/hub/nodes/:nodeId/dispatch`

Hub-outbound job dispatch. The hub sends a full-context job spec (argv, cwd, env, stdin payload, timeout, opaque `context` blob) to `coven executor run-job` on the node, so the stateless executor needs no local durable authority.

Request:

```json
{
  "jobId": "job_01J...",
  "command": ["sh", "-c", "…"],
  "cwd": "/work/checkout",
  "env": { "KEY": "value" },
  "stdin": "optional payload",
  "timeoutSeconds": 300,
  "requiredCapabilities": ["gpu"],
  "context": { "workspaceId": "workspace_01J..." }
}
```

`jobId` is optional (the hub generates `job_<uuid>` when omitted). Required capabilities are checked against the node's last-known capability metadata (`409 executor_capability_mismatch`). The executor replies with a normalized result envelope, persisted with the dispatch record:

```json
{
  "jobId": "job_01J...",
  "nodeId": "compute-primary",
  "createdAt": "2026-07-06T12:00:00Z",
  "envelope": {
    "protocolVersion": "coven.executor.v1",
    "jobId": "job_01J...",
    "status": "completed",
    "exitCode": 0,
    "stdout": "…",
    "stderr": "…",
    "startedAt": "2026-07-06T12:00:00Z",
    "finishedAt": "2026-07-06T12:00:05Z",
    "durationMs": 5000,
    "error": null
  }
}
```

Envelope `status` is one of `completed`, `failed`, `timeout`, `rejected`, or `transport_error` (synthesized by the hub-side dispatcher when the node is unreachable or replies with a malformed envelope, returned as `502 executor_unreachable` with the envelope in `details`). A dispatch doubles as an availability observation, and when `jobId` names a job on the hub queue, that job's state advances from the envelope (`completed`, or `failed` for `failed`/`timeout`/`rejected`); a transport error leaves the queued job held so no work is lost.

### `GET /api/v1/hub/dispatches/:jobId`

Returns the persisted dispatch record — full job spec, normalized result envelope (or `null` while in flight), status, node id, and timestamps — or `404 executor_job_not_found`.

### `POST /api/v1/hub/jobs`

Enqueues a job on the persistent global queue with state `queued`. `jobId` is optional (the hub generates `job_<uuid>` when omitted). Duplicate ids return `409 job_already_queued`.

```json
{
  "jobId": "job_01J...",
  "requiredCapabilities": ["gpu"],
  "priority": 5,
  "loopId": "loop_01J...",
  "payload": { "kind": "loop-run" }
}
```

Job states: `queued`, `assigned`, `held`, and the terminal states `completed`, `failed`, `cancelled`.

### `GET /api/v1/hub/jobs?state=...` and `GET /api/v1/hub/jobs/:jobId`

List queued jobs (optionally filtered by `state`, ordered by priority then age) or fetch one job. The single-job response includes the job's routing-table entry under `route` (or `null` when unrouted).

### `POST /api/v1/hub/jobs/:jobId/assign`

Assigns the job to an executor from the persistent node registry. With an empty body, the hub picks the best available node by capability match, then lowest queue pressure, then role rank (`compute_executor` before `stationary_executor` before `hub` before `laptop_local`). Passing `{ "nodeId": "..." }` forces a specific registered node (`409 node_unavailable` / `409 node_missing_capabilities` when it cannot take the job).

On success the hub persists, in one pass:

- the job's state (`assigned`) and `assignedNodeId`;
- a routing-table entry mapping the job to the node;
- a scheduler decision record (readable at `GET /api/v1/scheduler/decisions/:id`); and
- the target node's rebuilt subqueue and queue pressure.

If no registered node qualifies, the call returns `409 no_available_node` and the job stays `queued`.

### `POST /api/v1/hub/jobs/:jobId/complete`

Marks a job terminal (`{ "state": "completed" | "failed" | "cancelled" }`, defaulting to `completed`), removes it from its executor subqueue, and refreshes the node's queue pressure. Terminal jobs cannot be reassigned (`409 job_not_assignable`).

An optional `resultSummary` (at most 8 KiB after trimming; an empty or longer
value is `400 invalid_request` and changes nothing) is posted once into the
instance main session as a notice with `source_kind` `hub` and `source_id` the
job id. Under the main-session scope gate, the terminal state, the notice, and
the job's `delivered` record with its `noticeId` commit in one transaction.
If the notice cannot be posted, or posting would evict an undelivered notice
(the scope already holds 20 pending), the job still completes and its delivery
is recorded `failed` with a `reason`. A job id outside `[A-Za-z0-9._:-]`
cannot name a notice, so its summary is recorded `failed` the same way. A job delivers at most once: a repeated
completion keeps the first summary and notice. The job body from this route
and from `GET /api/v1/hub/jobs/:jobId` carries `resultSummary` and `delivery`
(both `null` until a completion supplies a summary), in the same shape as an
automation run's `delivery`, including the notice's fate.

### `GET /api/v1/hub/routing`

Returns the persistent routing table:

```json
{
  "routes": [
    {
      "jobId": "job_01J...",
      "nodeId": "compute-primary",
      "decisionId": "sched_01J...",
      "reason": "compute-primary selected from hub registry by capability match and queue pressure",
      "createdAt": "2026-07-06T12:00:00Z",
      "updatedAt": "2026-07-06T12:00:00Z"
    }
  ]
}
```

### `GET /api/v1/hub/status`

Returns the hub role, identity, node availability, and queue depths:

```json
{
  "role": "hub",
  "hubId": "hub_01J...",
  "nodes": [ { "nodeId": "compute-primary", "available": true, "queuePressure": 1 } ],
  "nodesTotal": 1,
  "nodesAvailable": 1,
  "globalQueue": { "queued": 0, "assigned": 1, "held": 0, "total": 1 },
  "executorQueues": [ { "nodeId": "compute-primary", "jobIds": ["job_01J..."], "updatedAt": "2026-07-06T12:00:00Z" } ]
}
```

`hubId` is the same stable identity embedded as `sourceHub.hubId` in generated travel profiles.

Restart and supervision guidance for hub daemons lives in [`HUB-OPERATIONS.md`](HUB-OPERATIONS.md).

## Raw artifact access (`v1`)

`GET /api/v1/sessions/:id/artifacts/:artifactId?raw=1` is intentionally narrow. It is unavailable unless raw artifact persistence is explicitly enabled in local privacy settings. Disabled installs return:

```json
{
  "error": {
    "code": "raw_artifacts_disabled",
    "message": "Raw artifact persistence is not enabled.",
    "details": {
      "sessionId": "session-1",
      "artifactId": "event-1"
    }
  }
}
```

### Incremental read pattern

1. Poll `GET /events?sessionId=<id>` to get all events (with optional `limit`).
2. Use `nextCursor.afterSeq` in subsequent requests: `GET /events?sessionId=<id>&afterSeq=<seq>`.
3. Repeat until `hasMore` is `false`.

This gives clients stable incremental reads. Exactly-once delivery also requires client-side checkpointing and idempotency.

```mermaid
sequenceDiagram
  participant Client
  participant Daemon as /api/v1/events

  Client->>Daemon: GET ?sessionId=S1
  Daemon-->>Client: { events: [seq 1..50], nextCursor: { afterSeq: 50 }, hasMore: true }
  Client->>Client: persist last seq = 50
  Client->>Daemon: GET ?sessionId=S1&afterSeq=50
  Daemon-->>Client: { events: [seq 51..78], nextCursor: { afterSeq: 78 }, hasMore: false }
  Client->>Client: persist last seq = 78

  note over Client,Daemon: Client crash + restart
  Client->>Daemon: GET ?sessionId=S1&afterSeq=78
  Daemon-->>Client: { events: [seq 79..82], nextCursor: { afterSeq: 82 }, hasMore: false }
```

Persisting `afterSeq` survives daemon restarts: events are append-only and seq numbers are monotonic, so a resumed poll always picks up where it stopped.

## Live control response shapes (`v1`)

Both live-control endpoints return the same accepted response shape on success:

- `POST /api/v1/sessions/:id/input`
- `POST /api/v1/sessions/:id/kill`

```json
{
  "ok": true,
  "accepted": true
}
```

Shared non-success responses use the structured error envelope:

- `404` when the session does not exist:

```json
{
  "error": {
    "code": "session_not_found",
    "message": "Session was not found.",
    "details": { "sessionId": "session-1" }
  }
}
```

- `409` when the session exists but is not live:

```json
{
  "error": {
    "code": "session_not_live",
    "message": "Session is not live.",
    "details": { "sessionId": "session-1" }
  }
}
```

The session lookup (and its `404 session_not_found`) always runs first, even
against a bound session with a malformed or missing proof. On legacy bound
input, JSON and the complete O2 proof are then validated before the route's O3
location rule: absent/incomplete proof is `execution_binding_required`,
malformed shape/contract/digest retains its invalid/unsupported error, and only
a complete valid-but-different proof is `execution_binding_mismatch`. After an
exact proof, absent `requestAdoption` is `request_adoption_required`; supplying
that forbidden member is `request_adoption_invalid` at `requestAdoption`. The
legacy route never reaches liveness or input delivery. Bound kill rejects a
supplied `requestAdoption` first, then requires the same complete exact O2 proof
before the existing `409 session_not_live` and external checks. See
[Psyche execution binding contract (`v1`)](#psyche-execution-binding-contract-v1)
for the complete precedence and static field paths.

## comux and OpenClaw bridge compatibility

- comux reads the `capabilities` object from `/api/v1/health` to decide which features to use.
- The external OpenClaw bridge plugin (`packages/openclaw-coven`) is updated in this repo alongside the daemon and uses `apiVersion === "coven.daemon.v1"` as its contract guard.
- Client updates to use `afterSeq` cursors and paginated event envelopes may happen independently of the daemon update; the daemon-enforced shape is the source of truth.
- The `supportedApiVersions` field has been removed from the health response in `coven.daemon.v1`; clients should check `apiVersion` directly.

## Compatibility and migration policy

- `coven.daemon.v1` clients may rely on the documented field names and top-level response shapes above.
- Additive fields are backward compatible. Clients should ignore unknown fields when safe.
- Any incompatible change must ship under a new `apiVersion` value exposed by `GET /api/v1/health` or its successor route.
- Before a client switches to a new major contract, the Coven repo should publish updated contract docs and a migration note that maps the old shape to the new one.

## Recommended client handshake

1. Call `GET /api/v1/health`.
2. Verify `apiVersion === "coven.daemon.v1"` exactly.
3. Require `ok === true`; do not coerce or accept truthy values.
4. Verify `capabilities.structuredErrors === true`.
5. Verify `capabilities.sessions === true` before session requests and
   `capabilities.events === true` before event requests.
6. Check `capabilities.eventCursor === "sequence"` before using `afterSeq` pagination.
7. Check `capabilities.sessionLaunchPolicy === true` before sending
   `launchPolicy`; a missing, false, or malformed value means unsupported.
8. For an integration that negotiates a standalone O2 operation such as bound
   kill, use `capabilities.executionBindingContracts` and require
   `"psyche.execution_binding.v1"`.
9. Before every adopted launch or input, and only after steps 2 and 3 pass,
   require
   `capabilities.requestAdoptionContracts` to be an array containing the exact
   `"psyche.request_adoption.v1"` literal; this O3 value advertises the
   composite route contract. The bundled adopted client checks this field, not
   `executionBindingContracts`, and never falls back. Still send the complete
   exact O2 proof on every request.
10. Only then depend on the documented `v1` sessions/events shapes.

## Scope boundary

The `coven.daemon.v1` contract covers daemon health, capability discovery,
action routing, sessions, events, live input, live kill, travel-mode
profile/delta reconciliation, scheduler decision/recovery routes, and the
Psyche execution-binding and request-adoption contracts described above. Do
not treat route names outside this document as reserved API until they are
implemented and documented here.

## Owner-local Psyche digest exchange

The Unix owner-local daemon supports the opt-in `coven.psyche.invocation.v1` profile for an R0 digest of up to 4,096 public UTF-8 bytes. Each action goes to `POST /api/v1/actions` over the controller socket. Discover the bridge action names under `coven.automations` in `GET /api/v1/capabilities`. The producer validates the installed consumer's profile and audience on its read-only `automation host-count` before reserving a fresh attempt. The consumer independently authenticates the signed invocation and execution binding. [Consumer implementation](https://github.com/OpenCoven/psyche/issues/93)

Provision two installed candidate binaries, a disposable controller home, a separate Psyche data directory, and a project directory outside both. Run the matching daemon and create and register a familiar in that home. The following shell snippets use `COVEN_HOME`, `PSYCHE_BINARY`, `PSYCHE_DATA` and `PROJECT` as absolute paths. [Familiar creation](reference/cli-familiar-create.md) · [Ledger registration](reference/cli-familiar-ledger.md)

```sh
umask 077
mkdir -p "$COVEN_HOME/psyche-bridge" "$PSYCHE_DATA" "$PROJECT"
chmod 700 "$COVEN_HOME/psyche-bridge"
coven daemon start
coven familiar create Sage --id sage
coven familiar-ledger register sage
action() {
  curl --silent --show-error --fail-with-body --unix-socket "$COVEN_HOME/coven.sock" -H 'Content-Type: application/json' --data-binary @- http://localhost/api/v1/actions
}
bridge="$COVEN_HOME/psyche-bridge"
jq -n --arg exe "$PSYCHE_BINARY" --arg sha "$(shasum -a 256 "$PSYCHE_BINARY" | cut -d' ' -f1)" '{executable:$exe,executableSha256:$sha}' > "$bridge/integration.json"
printf '%s' '{"action":"coven.automations.psyche.pin.v1","profile":"coven.psyche.invocation.v1"}' | action | jq -e '.result' > "$bridge/public-pin.json"
```

The pin is the producer's public dispatch-authority record. Install it in the consumer configuration as a separate owner action. Keep historical pins and their validity and revocation metadata with retained executions. The consumer ignores trust material supplied in execution packets. The producer verifies and executes a private snapshot of the pinned Psyche binary using only the fixed adoption and lookup commands for execution. Receipt lookup and historical verification can use retained proof after the producer goes offline.

```sh
python3 - "$bridge" "$PSYCHE_DATA" "$COVEN_HOME/coven.sock" <<'PY'
import json, pathlib, sys
bridge, data, socket = sys.argv[1:]
pin = json.loads(pathlib.Path(bridge, "public-pin.json").read_text())
lines = ['schema_version = "psyche.config.v1"', 'data_dir = ' + json.dumps(data),
         '[coven]', 'socket = ' + json.dumps(socket), 'required_api_version = "coven.daemon.v1"',
         '[[extensions."psyche.automation.v1".pins]]']
lines += [key + ' = ' + json.dumps(value) for key, value in pin.items() if value is not None]
pathlib.Path(bridge, 'config.toml').write_text('\n'.join(lines) + '\n')
PY
chmod 600 "$bridge/integration.json" "$bridge/config.toml"
printf %s 'public digest input' > "$PROJECT/psyche-input.txt"
jq -n --arg cwd "$PROJECT" --rawfile text "$PROJECT/psyche-input.txt" '{
  action:"coven.automations.definition.create.v1",adoptionKey:"digest-example:create:1",
  definition:{schemaVersion:1,id:"digest-example",name:"Digest example",status:"ACTIVE",
    rrule:"FREQ=DAILY;BYHOUR=9",timezone:"utc",misfire:"latest",overlap:"forbid",
    runtime:"psyche",timeoutMinutes:5,familiarId:"sage",cwd:$cwd,prompt:"Digest the public input.",
    authority:{actionType:"analysis.read",riskClass:"R0",capabilities:["analysis.read"],proposalSafe:false,
      scopes:[{kind:"filesystem",root:"project",path:"psyche-input.txt",access:"read",recursive:false}],
      psycheRequest:{operation:"sha256",text:$text}}}}' | action
```

In the live exchange the child prints one newline-delimited `{"status":"admission_challenge","nonce":"…"}` frame with 32 fresh random bytes in lowercase hex. Coven sends a signed `coven.psyche.host-admission.v1` JSON object on stdin covering `audience`, `producerInstance`, `invocationKey`, `attemptId`, `requestDigest`, `bindingDigest`, `invocationDigest`, `nonce` and `issuedAt`. The producer signs the raw SHA-256 of the domain, one NUL and canonical JSON without the top-level integrity and authentication records. The consumer checks its own nonce and a ten-second issuance window within the original grant interval. Both admission and result frames are bounded, and the permit is available only to the live child.

### Two-lane definition registration

A definition may opt into the experimental `coven.psyche.two-lane-digest.v1` request by supplying `{"profile":"coven.psyche.two-lane-digest.v1","operation":"sha256-then-verify","text":"public input"}` as `authority.psycheRequest`. The same exact R0 grant and 4,096-byte UTF-8 bound apply. Definition creation, readback and exact command replay retain the request. The owner-local digest-v1 dispatch route refuses this profile with `CAPABILITY_UNSUPPORTED` before negotiation or reservation. The opt-in owner-local dispatch route requires the pinned Psyche host to advertise the exact pair profile and two distinct worker enrollments before Coven reserves an attempt. Coven signs both enrolled descriptors and the request on that one attempt. Psyche records the worker results and dependency, and Coven settles only against the correlated aggregate. For rollback, disable fresh admission and retain the compatible reader and existing receipts. [Paired qualification](https://github.com/OpenCoven/psyche/issues/98)

### Two-lane terminal failure

A definition may instead opt into the experimental `coven.psyche.two-lane-digest.v2` request by supplying `{"profile":"coven.psyche.two-lane-digest.v2","operation":"sha256-then-verify","text":"public input","expectedDigest":"sha256:<64 lowercase hex>"}`. `expectedDigest` is required under this profile and refused under every other. For literal input Coven signs it as opaque request content and never compares it with the text. The grant, the 4,096-byte bound and both worker grants are the same as in v1. The descriptor version is `sha256-then-verify.2`.

Dispatch, lookup, reconcile and settle take `"profile":"coven.psyche.two-lane-digest.v2"`. Each pair profile is selected only by its own definition and command. Before reserving an attempt, Coven asks the pinned host for this exact profile with `pair-host-count --profile coven.psyche.two-lane-digest.v2` and requires its two distinct worker enrollments. A host that does not advertise it returns `CAPABILITY_UNSUPPORTED` and creates no attempt. The v1 negotiation is unchanged, so an earlier host still serves v1.

Psyche returns a `psyche.automation.two-lane-result.v2` aggregate with `outcome`, both worker outcomes in dependency order and, on failure, `failedDependency` naming the verifier's role and assignment digest. Before accepting it, Coven recomputes the whole aggregate from its signed invocation, request and enrollment. Only the two entry digests come from the presented result. An aggregate that reports a failure the request does not imply, or a success where it implies a failure, is refused with `ADOPTION_REPLAY_MISMATCH` and the attempt stays open.

Settlement requires the host's retained result to equal the presented one. A succeeded aggregate settles as before. A failed aggregate marks the original attempt, occurrence and run `failed` and signs the existing base receipt and authority sidecar with this outcome:

```json
{"disposition":"failed","partialFailures":[{"step":"verifier","reason":"expectation_mismatch","recovered":false}],"recoveryDisposition":"not_required"}
```

The receipt names no `failureClass` and the attempt's stored failure class stays null, as for every authenticated runtime-reported failure. The failure is terminal. Exact replays of dispatch, lookup and settle return the same packet, result and receipt, and no second attempt, occurrence or run is created. A Psyche definition is limited to one attempt, so nothing retries it. A missing, crossed or malformed result, an exit without valid output and a lost acknowledgement are not failures. They leave the attempt started, and reconcile reports the host as `indeterminate`.

No store schema changes. The protected-step profiles continue only a v1 pair. For rollback, remove the v2 definition and the host's v2 enrollment. An earlier Coven refuses a v2 definition at registration, and v1 and single-digest receipts in the same store still verify. [Contract and owner decisions](https://github.com/OpenCoven/psyche/issues/120) · [Tracking issue](https://github.com/OpenCoven/coven/issues/1920)

### Finite check restriction

For `coven.psyche.two-lane-digest.v2` only, an owner can further restrict the definition with `authority.psycheFiniteOutcome`. Existing definitions omit this field or supply the exact agreement fingerprint as `sha256:` followed by 64 lowercase hexadecimal digits. A repeated check may instead use `registration:v1:` followed by 64 lowercase hexadecimal digits. Negotiate this form only with a producer that supports it. Earlier readers reject the unfamiliar prefix. Neither form establishes acceptance. Dispatch callers cannot supply terms, counters or clock values. Dispatch fails closed until the matching terms are registered.

Before constructing a finite Psyche intent, check the owner-local Automations capabilities for `coven.automations.psyche.finite.subject.v1`. Send only that `action`, `automationId`, `expectedRevision` and the full registration string as `expectedReference`. The producer checks the active definition and owner grant, the current ledger and the familiar’s actual declarations. It repeats this read after negotiating the installed v2 worker pair. Any disagreement, unsupported enrollment or extra request field refuses the observation. No transaction spans host negotiation. No approval, attempt, spending or worker launch occurs.

A successful result contains `profile: "psyche.finite-subject.v1"`, `status: "observed"`, the exact `reference`, the Psyche `subject` object and the `principal`, `familiar` and `checker` digest strings. The encoded result is at most 8 KiB. Keep it private to the owner. Verify the subject and its domain-separated pins with the Psyche producer and supply a separately sourced identity snapshot, criteria, scope, triggers, time window and budgets. This observation is unsigned. It cannot authorize work, establish current eligibility or replace owner confirmation. On a missing capability, retain the draft and wait for a compatible installation. Never reconstruct grants from a client cache.

New preparation and confirmation require the intent’s checker pin to match the enrolled digest and verifier pair on the installation that reads the intent. They require `coven.psyche.worker-admission.v1` and recheck the active owner and declarations. A changed pair must be reviewed under fresh terms. A completed ticket remains historical and reopens without reauthorizing work. Dispatch and worker entry still enforce their own current authority. To roll back, stop issuing new drafts and confirmations before reverting the reader. Existing decisions and accounting remain in their original stores.

For a registration reference, use the owner-local action `coven.automations.psyche.finite.prepare.v1` with a `candidate` containing a fresh nonzero UUID `operation`, `automationId`, `expectedRevision` and a `chain` of 1–32 exact `{intent, fingerprint}` links from the root through the proposed revision. Coven reopens the chain with its pinned Psyche reader and checks it against the current owner grant. Show the owner the returned binding, including the revision and limits, before asking for confirmation. Preparation creates a pending Threads decision for at most five minutes and grants no dispatch rights.

To confirm that exact registration, send `coven.automations.psyche.finite.approve.v1` with the complete returned `ticket` and `confirmRegistration: true`. Coven reopens the evidence and checks the binding again. Consumption and installation commit together. To withdraw a pending request, send `coven.automations.psyche.finite.withdraw.v1` with the same ticket. Withdrawal cannot revoke an installed agreement. After an interrupted response, use `coven.automations.psyche.finite.lookup.v1` with `operation`. A historical receipt cannot refresh authority or reset a budget. Prepare a new operation and obtain fresh confirmation for every changed revision or expired request.

Choose a unique registration reference before creating the definition. This lets the accepted Psyche fingerprint commit to the complete definition and grant without embedding that fingerprint in its own input. During trusted installation, Coven stores the reference as the unique terms operation and the final fingerprint as the spending key in one immutable row. The registration binds the exact automation revision and accepted `psyche.finite-subject.v1` digest. Coven recomputes that digest from the active grant and principal, full definition and authority restrictions, live ledger root, generation, identity revision, declaration, bundle and freshness policy. Each reservation and entry must still match the full signed attempt. A changed agreement needs a fresh reference and a new accepted revision. Revocation and spending use the accepted fingerprint.

The internal accounting path binds the immutable agreement to one definition digest, principal and familiar revision. The existing dispatch authority still verifies the fresh attempt-specific embodiment. A new reservation spends one check in the same transaction as the signed invocation. An exact lookup spends nothing. A lost response, withheld permit or failed worker cannot return a unit. Host and worker entry recheck the retained reservation, time window and current revision. Existing pause and activation fences still apply. Changing the definition requires a new accepted binding.

The separate repair allowance can be charged only against an authenticated, settled negative observation with the same current checker and unchanged input. A repeated observation cannot spend twice. The trusted coordinator must verify all other dependency revisions and obtain independent authorization before acting. There is no new dispatch command, automatic repair or effect permission.

To find the accepted history for a selected automation, check for `coven.automations.psyche.finite.inspect.v1` in the owner-local capabilities. Send that `action`, the exact `automationId` and the current positive definition revision as `expectedRevision`. Omit `agreementRevision` for the registration named by the definition. To inspect an earlier link, send its positive integer revision (at most 32). An explicit null, a missing link, an altered definition, a different owner or incomplete decision evidence fails the read. Refresh the selected definition before retrying. The reader never searches other owners or repairs missing records.

The result is at most 4 KiB. It includes the status fields below except the ticket, plus `definitionRevision`, `acceptedDefinitionRevision`, `previous` (the predecessor fingerprint or null), `startsAt`, `freshnessSeconds`, `response` and the `checker`, `criteria`, `scope` and `triggers` fingerprints. The older decision and its entire intent prefix must match the selected chain. Treat this as an observation of retained terms and charges. A checker fingerprint identifies the accepted policy. It supplies no fresh result, approval or authority to run.

Inspect a confirmed revision with `coven.automations.psyche.finite.status.v1`. Send the full registration `ticket`, the reviewed `expectedPrincipalId` from the proposal's `binding.projection.principal` and the approved `expectedFingerprint` from the registration receipt. The owner-local read checks the stored decision, consumption and terms together. A pending or withdrawn request, another owner, or a changed ticket or fingerprint returns the same refusal. Use `finite.lookup.v1` with the original operation for historical recovery.

The response contains the ticket, fingerprint, original confirmation time (`at`), `automationId`, agreement `revision`, `observedAt`, `expiresAt`, and the `limit`, `spent` and `remaining` counters for `checks` and `repairs`. An admitted check counts immediately. `checksWithoutSettlement` counts checks with no retained result, including ones whose replies were lost. Reconcile the original attempt before deciding what happened. This count cannot establish worker entry, cancellation or a refund.

The `status` describes registration restrictions in one store snapshot. In order of precedence it reports `revoked`, `superseded`, `expired`, `not_started`, `paused`, `blocked` (the binding cannot be revalidated), `check_budget_exhausted` or `registered`. None is a verdict on the outcome. Even a registered agreement with unused checks requires fresh worker enrollment, unchanged inputs and authority at admission and entry. Pausing the definition changes its revision. Reactivating it does not transfer this agreement to the new revision.

To permanently stop new admissions under that exact registration, send `coven.automations.psyche.finite.revoke.v1` with the same three fields and `confirmRevocation: true`. The daemon serializes this decision with reservations. The response contains `status: "revoked"`, the ticket and fingerprint. If the response is lost, repeat the same request. A first revocation of a superseded agreement is refused. A repeated revocation returns its original result without affecting any successor. Revocation leaves charged work, historical confirmation and receipts intact. It does not terminate an already running worker. Use the existing attempt stop and reconciliation controls for issued work.

Both actions require explicit capability discovery. They use the existing finite ledger and do not change its schema. A client rolling back to the previous registration interface can still retrieve the original receipt. That receipt cannot report later revocation. Keep a status-capable reader for that distinction.

The first successful preparation creates `automation_psyche_acceptance_v1` before the owner confirms anything. Older daemons that do not recognize this schema can refuse startup for the entire store, even after withdrawal. Keep a compatible reader available before preparing a request. If you roll back the client, stop new preparations and keep the compatible daemon for existing work and historical receipts. Withdrawal records a terminal decision and leaves the schema in place.

The private `automation_psyche_finite_v1` adjunct is installed only with trusted registration. Preserve its entire database and original receipts. An older reader may refuse this schema. To roll back, stop new admissions, reconcile issued attempts and retain the current reader for history. Never remove rows, strip the restriction or restore an earlier counter to retry a reservation.

### Observe a disposable project report

The owner can set `authority.psycheInputProjection` to `"disposable-report.v1"` on a new `coven.psyche.two-lane-digest.v2` definition. Keep `proposalSafe` false and use exactly the existing R0 `analysis.read` grant for `project/psyche-input.txt`. Choose a fresh `registration:v1:` reference. The installed reader must supply an `Observe` agreement with one to 16 checks and zero repairs, and the owner must approve this exact registration through Threads. Every changed definition or agreement needs fresh acceptance. Omitting the policy preserves the literal input rule.

The owner supplies the expected outcome as canonical JSON in the definition’s `psycheRequest.text`. For this selection only, the definition must pin its SHA-256 as `expectedDigest`. The expected outcome must fit in a report. Use a canonical, owner-private directory under the local temporary directory or `/tmp` on a supported Unix host. Store one complete UTF-8 report in the authorized file. The report can contain at most 4096 bytes including the envelope. Use RFC 8785 canonical bytes without a trailing newline.

```json
{"dependencies":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","outcome":{"ready":true},"revision":1}
```

The three fields are required. `dependencies` is the reporter’s SHA-256 commitment to its dependency vector, with 64 lowercase hex digits. `outcome` is a nonempty JSON object with at most 16 levels including the object itself and each scalar leaf. All numbers must be safe integers and `revision` must be positive. Change the revision whenever any content changes. Within an agreement the same revision may be checked again only with identical content. Coven authenticates every charged sample before ordering revisions. A lower revision, changed content under the same revision or incomplete history blocks a fresh check. A delayed attempt cannot receive another permit after a newer report revision has been charged.

Dispatch takes the ordinary v2 arguments. Coven reads the report under the writer lock and signs the canonical outcome as the request text with the original expectation. It records a separately signed observation in the same immutable check charge. The host must negotiate per-worker admission. Coven reopens the registration, authority and complete sample before releasing the host permit and each worker permit. If the sample changes, further entry stops and the charge remains spent. The digest and verifier check the supplied outcome bytes. A mismatch settles as a verifier failure. The check cannot prove the accuracy, freshness or provenance of external source data and cannot fund repairs.

An owner can read the signed observation through the advertised `coven.automations.psyche.report.lookup.v1` action with `profile` set to `coven.psyche.disposable-report.v1`, the original `adoptionKey` and the agreement’s `expectedFingerprint`. The result contains exactly `packet`, nullable `receipt` and `reportEvidence`. The existing lookup still returns only `packet` and `receipt`.

The original dispatch key signs `reportEvidence` in the `opencoven:coven-psyche-disposable-report:v1` domain with the usual NUL separator, JCS body, `integrity` and `authentication`. The covered fields are `profile`, `agreement` (accepted fingerprint), `agreementRevision`, `packetDigest`, `sourceDigest`, `dependencies` and `revision`. The two digests cover the complete canonical packet and complete report respectively. Reconstruct the report with the signed dependencies, report revision and parsed packet request text. Verify the original owner, project definition, agreement, enrolled workers and receipt before attributing an outcome. A missing receipt leaves the result unsettled.

After a lost reply, use the original key. Historical reads and exact replay use retained evidence without resampling or replenishing the allowance. A fresh check requires a new key. To roll back, stop new admissions and retain a compatible daemon for outstanding work and history. Older readers can reject the definition or skip the report read. Preserve the existing database and signed records together.

### Role-catalog pin

A definition may instead opt into the experimental `coven.psyche.role-catalog.v1` request. The request is `{"profile":"coven.psyche.role-catalog.v1","operation":"sha256-then-verify","text":"public input","catalogDigest":"sha256:82a3236df417fa7dfa109838c7af48ceebe76aaa0528361a09f32b40e637e19e"}`.
- `catalogDigest` pins Psyche's orchestration role catalog v1. It is required under this profile and refused under every other.
- This profile pins only catalog v1, so Coven refuses any other pin at registration. Catalog v2 belongs to its own profile below.
- The grant, the 4,096-byte bound and both worker grants are the two-lane pair's. The descriptor adds `catalogDigest`, and its version is `role-catalog.1`.

**Familiar restrictions.** The owner declares the familiar restriction of each role in `authority.psycheFamiliarRestrictions`, for example `{"digest":"unrestricted","verifier":"unrestricted"}`.
- Only a role-catalog request may carry it.
- Its keys must be roles of the catalog the request pins: catalog v1 roles here. Each value is 1–128 printable ASCII bytes without spaces.
- Coven signs exactly the declared value and signs none for a role the owner leaves out. Psyche admits only `"unrestricted"`, so an undeclared or other restriction is denied there.

**Dispatch.** Dispatch, lookup, reconcile and settle take `"profile":"coven.psyche.role-catalog.v1"`.
- Before reserving an attempt, Coven runs `pair-host-count --profile coven.psyche.role-catalog.v1`. It requires `supportedCatalogs` to include catalog v1 and the advertised enrollment to name catalog v1 with exactly one digest and one verifier worker. Otherwise it returns `CAPABILITY_UNSUPPORTED` and creates no attempt.
- Coven signs the advertised enrollment in its advertised order, because Psyche requires the signed enrollment to equal its owner's exactly. It replaces each worker's `familiarRestriction` with the definition's declaration.

**Result.** Psyche returns a `psyche.automation.role-catalog-result.v1` aggregate. It has the `two-lane-result.v1` shape and adds `catalogDigest` and `admittedDigest`. Each assignment digest also commits both.
- Before accepting it, Coven recomputes the admitted set (`psyche.experimental.role_assignment.v1`) from catalog v1's pinned roles, the signed enrollment and the binding's grant. Each role's effective grant is its ceiling intersected with that grant.
- Coven requires the result to commit exactly that set. Only the two entry digests come from the presented result.
- No admitted set exists unless every signed restriction is `"unrestricted"`, so no result settles for an enrollment Psyche had to deny.
- A result that differs is refused with `ADOPTION_REPLAY_MISMATCH`, and the attempt stays open. Neither two-lane result may carry `catalogDigest` or `admittedDigest`.

**Settlement.** It is the v1 pair's. A succeeded result signs the existing base receipt.

**Compatibility and rollback.** No store schema changes, and the two-lane requests, descriptors, results and receipts are unchanged. The protected-step profiles continue only a v1 pair. For rollback, remove the role-catalog definition and the host's role-catalog enrollment. An earlier Coven refuses a role-catalog definition at registration. [Psyche contract](https://github.com/OpenCoven/psyche/pull/151) · [Owner decisions](https://github.com/OpenCoven/coven/issues/1964)

### Working roles (role-catalog v2)

A definition may instead opt into the experimental `coven.psyche.role-catalog.v2` request. An implementer lane proposes, and its result settles only with the approval of a reviewer lane on a different enrolled worker. The request is `{"profile":"coven.psyche.role-catalog.v2","operation":"propose-then-review","text":"public input","catalogDigest":"sha256:d4a8dc99c987a9fddbc267b1682d3b20c1b0cc0d65b15e877329d89b12acedf1"}`.
- `catalogDigest` pins Psyche's orchestration role catalog v2, which adds the `implementer` and `reviewer` roles. This profile accepts no other pin and no other operation. No earlier profile accepts this pin or this operation.
- The request carries no expectation and no verdict. The proposal is the signed text, and the reviewer approves it exactly when it is not empty, so Coven can recompute the whole result.
- The grant and the 4,096-byte bound are the two-lane pair's. The implementer holds the digest worker's read grant and the reviewer holds none. The descriptor names the two roles and `propose-then-review`, carries `catalogDigest`, and has version `role-catalog.2`.

**Familiar restrictions.** `authority.psycheFamiliarRestrictions` works as above, with keys `implementer` and `reviewer`. A catalog v1 role key is refused under this profile, and these keys are refused under the v1 profile.

**Dispatch.** Dispatch, lookup, reconcile and settle take `"profile":"coven.psyche.role-catalog.v2"`.
- Before reserving an attempt, Coven runs `pair-host-count --profile coven.psyche.role-catalog.v2`. It requires `supportedCatalogs` to include catalog v2 and the advertised enrollment to name catalog v2 with exactly one implementer and one reviewer.
- The two workers must have different identities and different executables, so one worker never reviews its own proposal. A self-review, a role the catalog does not name, a second implementer and a worker that carries its own grant are each refused with `CAPABILITY_UNSUPPORTED`, and no attempt is created.
- Coven signs the advertised enrollment as for the v1 profile.

**Result.** Psyche returns a `psyche.automation.role-catalog-result.v2` aggregate with `outcome`, `catalogDigest`, `admittedDigest` and two `psyche.automation.review-outcome.v1` lane frames, implementer first.
- The implementer frame is `{profile, outcome: "succeeded", role: "implementer", assignmentDigest, outputDigest, entryDigest}`. `outputDigest` is the SHA-256 of the signed text.
- An approving reviewer frame adds `predecessorDigest` and repeats `outputDigest`, both equal to the proposal digest. The aggregate's `outcome` is `succeeded`.
- A rejecting reviewer frame has `outcome: "failed"`, `predecessorDigest` and `failure: {code: "review_rejected", proposalDigest}`, with no `outputDigest`. The aggregate's `outcome` is `failed` and it names `failedDependency: {role: "reviewer", assignmentDigest}`.
- The reviewer's assignment digest commits the digest of the implementer's retained frame as its dependency. Every assignment digest commits the catalog and the admitted set.
- Coven recomputes the admitted set from catalog v2's pinned roles as above, then recomputes the whole aggregate from the signed invocation, request and enrollment. Only the two entry digests come from the presented result.
- An implementer frame with no reviewer frame, with a second implementer frame, with a review of another proposal, or with the verdict the signed text does not imply is refused with `ADOPTION_REPLAY_MISMATCH`, and the attempt stays open.

**Settlement.** An approval signs the existing base receipt with `disposition: "succeeded"`. A rejection is terminal and signs `{"disposition":"failed","partialFailures":[{"step":"reviewer","reason":"review_rejected","recovered":false}],"recoveryDisposition":"not_required"}`, with no `failureClass`, as for the outcome profile's mismatch. Nothing retries it.

**Worker admission.** A host that advertises worker admission asks before each lane with the role keys `implementer` and `reviewer`. Coven admits the reviewer only for the assignment that depends on the retained implementer frame. It refuses a reviewer request under any other role key or assignment.

**Compatibility and rollback.** No store schema changes. Every two-lane and catalog v1 request, descriptor, result and receipt is unchanged, and receipts of those profiles in the same store still verify. The protected-step profiles continue only a v1 pair. For rollback, remove the v2 definition and the host's `psyche.automation.role-catalog.v2` enrollment. An earlier Coven refuses a v2 definition at registration. [Psyche contract and owner decisions](https://github.com/OpenCoven/psyche/issues/157) · [Tracking issue](https://github.com/OpenCoven/coven/issues/1996)


Definitions with a `sha256` request under `authority.psycheRequest` dispatch through the versioned owner-local exchange. An existing external harness named `psyche` retains its normal scheduling and manual launch behavior. The daemon checks the current owner activation, familiar revision and Threads decision, confirms the file under the declared project grant contains the exact pinned bytes, and commits a run, attempt, execution binding and invocation in one SQLite transaction. The verified Psyche process generates a fresh nonce before host entry. Coven checks live authority and durably records the signed, attempt-bound nonce response in the `opencoven:coven-psyche-host-admission:v1` domain before releasing any bytes. After the commit and durability barrier, Coven reacquires the issuer writer lock, rechecks the grant, deadline, original signer and exact issuance, and holds the lock during child delivery and completion. A retained packet alone cannot obtain a new host entry. An ordinary harness launch or scheduler tick cannot start this action.

```sh
printf '%s' '{"action":"coven.automations.psyche.dispatch.v1","profile":"coven.psyche.invocation.v1","automationId":"digest-example","expectedRevision":1,"adoptionKey":"digest-example:attempt:1"}' > "$bridge/dispatch.json"
action < "$bridge/dispatch.json" | jq -e '.result' > "$bridge/execution.json"
jq '{action:"coven.automations.psyche.settle.v1",profile:"coven.psyche.invocation.v1",adoptionKey:"digest-example:attempt:1",result:.result}' "$bridge/execution.json" | action | jq -e '.result' > "$bridge/receipt.json"
"$PSYCHE_BINARY" --config "$bridge/config.toml" automation verify --receipt "$bridge/receipt.json"
"$PSYCHE_BINARY" --config "$bridge/config.toml" automation host-count
```

A lost dispatch reply is recoverable with the identical `dispatch.json`. The daemon calls the installed consumer's read-only lookup after an existing reservation, even after either process restarts. If the host returns no correlated result, the exchange reports `ILLEGAL_TRANSITION` and retains the reservation. Settlement checks the full result against the actual host record and its deterministic expected output. The run, attempt, base receipt, signed terminal evidence, receipt event and result association commit together. Subsequent settlement can replay the stored receipt while the consumer is offline. The entitled `lookup` action takes only `profile` and `adoptionKey` and returns `{packet,receipt}` with a null receipt until settlement. A divergent key reuse or substituted execution reports `ADOPTION_REPLAY_MISMATCH`. The existing receipt projection continues to apply its redaction policy.

To disable fresh work, pause the definition using its current revision. Preserve the controller database, public trust records and Psyche data directory together while resolving outstanding attempts. Reservation and receipt use FULL synchronous authority transactions with checked namespace barriers. At startup the controller compares every bridge table, index, foreign key and trigger with the canonical version before accepting existing bridge state. The controller installs the versioned adjunct in the transaction that records the first authorized reservation. Inspection and refused dispatch leave unused stores free of bridge tables. Older binaries lack the exchange and cannot interpret its definitions. Use a tested pre-upgrade backup in a separate directory for rollback, and keep the upgraded stores for recovery and audit. A missing host record after the dispatch reservation remains indeterminate.


### Reconcile a fenced producer attempt

Pause fresh admissions and preserve the controller database, authority key history, independent consumer configuration and original host data before investigating an interrupted attempt. Use the original adoption key with the owner-local reconciliation action. It inspects the producer journal, the independently pinned host and any committed receipt. The action leaves the attempt fenced. It never issues an admission or signs a replacement receipt. Use the definition pause to withdraw fresh authority for the whole definition. An exact owner stop applies only to its named attempt.

```sh
jq -n --arg key "$ADOPTION_KEY" '{action:"coven.automations.psyche.reconcile.v1",profile:"coven.psyche.invocation.v1",adoptionKey:$key}' | action | jq -e '.result'
jq -n --arg id "$ORIGINAL_KEY_ID" '{action:"coven.automations.psyche.pin.v1",profile:"coven.psyche.invocation.v1",keyId:$id}' | action | jq -e '.result'
```

To stop one reserved Psyche attempt, obtain its immutable attempt ID from the producer lookup and choose a separate cancellation adoption key. The existing flat or command-envelope `attempt.cancel.v1` route requires the authenticated owner-local transport. Preserve the exact attempt, cancellation key and request bytes across retries.

```sh
attempt_id=$(jq -n --arg key "$ADOPTION_KEY" '{action:"coven.automations.psyche.lookup.v1",profile:"coven.psyche.invocation.v1",adoptionKey:$key}' | action | jq -er '.result.packet.invocation.attemptId')
jq -n --arg id "$attempt_id" --arg key "$CANCEL_KEY" '{action:"coven.automations.attempt.cancel.v1",attemptId:$id,adoptionKey:$key}' > "$bridge/stop.json"
action < "$bridge/stop.json"
```

A new `CANCEL_PENDING` on this bridge records the owner stop in the same durable transaction as its adoption. Both permit signing and live delivery consult the exact fence under the producer writer lock. A reopened store continues to refuse admission. When the original dispatcher confirms it withheld the permit before issuance, it cancels the correlated attempt, run and occurrence together. Replaying the original stop then returns `cancelled`. Reusing a cancellation key with changed request bytes returns `ADOPTION_REPLAY_MISMATCH`. Rejections retained by older versions keep their original outcome and confer no stop authority. Inspect the reconciliation report and use a fresh cancellation key to request a stop after upgrading.

Reconciliation reports `stop: null` when the store has no exact stop evidence. `requested` means future admission is fenced and the outcome remains pending. `confirmed_no_entry` requires the retained no-delivery confirmation and all three correlated terminal states. `confirmed_terminated` requires the issued host permit, the retained termination of the stopped worker and all three correlated cancelled states (see [Stop a running worker](#stop-a-running-worker)). `effect_observed` records the independent host result or a verified original receipt. Preserve and settle that original result. Once a receipt exists the cancel route returns `ILLEGAL_TRANSITION`. `evidence_conflict` and `evidence_unavailable` require preserving the original producer and host stores. A missing dispatcher, an old backup or a missing host result cannot confirm cancellation. The producer installs the stop table and its immutable constraints with the first owner stop. An older binary can inspect a pre-upgrade backup in isolation. Retain the upgraded store and its exact-stop history for recovery.

#### One admission per worker assignment

A pair host can advertise `"workerAdmission":"coven.psyche.worker-admission.v1"` in its `pair-host-count` report. Coven then holds the writer lock only while each permit crosses the pipe, so an owner stop can commit while a worker runs. The host permit admits the reservation and enters no worker. Before each worker the child prints one frame and waits for one answer.

```json
{"status":"worker_admission_challenge","nonce":"<64 lowercase hex>","executionId":"psyche-execution:…","role":"digest","assignmentDigest":"sha256:…","dependency":null}
```

The digest lane comes first with a `null` dependency. The verifier lane names the retained digest outcome it consumes. Coven recomputes the assignment digest from its own signed invocation and enrollment and refuses any other value. Under the writer lock it rechecks the exact stop, the current grant, the authorization window and the original signer, signs the permit and writes it to the child. The permit is a signed `coven.psyche.worker-admission.v1` object covering the host permit's correlation fields plus `executionId`, `role`, `assignmentDigest`, `dependency`, `nonce` and `issuedAt`, signed in the domain `opencoven:coven-psyche-worker-admission:v1`. The consumer accepts it for ten seconds. The dispatching process decides each lane once and in order, and a refused lane ends the exchange. No other process can ask.

A stop or a withdrawn grant that commits before a lane is decided refuses that lane, and the dispatch returns the same refusal (`CANCEL_PENDING` or `AUTHORITY_REQUIRED`). A replayed dispatch only reads. A lane admitted before the stop may still complete. Its outcome stays pending until the original result is retained or the attempt is otherwise reconciled. Refusing a lane after the host permit was delivered does not confirm `confirmed_no_entry`. Read the host's own entry counts to see which worker entered.

The `coven.psyche.role-catalog.v1` profile runs the same two lanes and uses the same exchange. Its assignment digest also commits `catalogDigest` and `admittedDigest`, and Coven recomputes the admitted set from catalog v1, the signed enrollment and the binding's grant. An enrollment with any worker that is not `unrestricted` has no admitted set, so Coven admits no lane of it. The `coven.psyche.role-catalog.v2` profile uses the same exchange with the role keys `implementer` and `reviewer`.

A host that advertises nothing uses the earlier exchange, in which one host permit covers both workers and the writer lock spans the exchange. An unknown `workerAdmission` value is refused with `CAPABILITY_UNSUPPORTED` before reservation. Worker admission stores nothing, so it changes no schema and an earlier producer can still open the store.

#### Stop a running worker

On this channel the dispatching process can also stop the worker it admitted. While an admitted worker runs, Coven checks for a committed owner stop of the same attempt each time the host is quiet. The stop must be unconfirmed, its `attempt.cancel.v1` request adopted, and the attempt still running with no retained result. Coven then takes the writer lock, rechecks the reservation, the issued host permit and the original signer, and writes one `worker_stop` line. It writes this line unasked, at most once per dispatch, and only for the running lane: after that lane's permit was delivered and before the host's next frame. The line is a signed `coven.psyche.worker-stop.v1` object, the worker admission permit without `dependency`:

```json
{"profile":"coven.psyche.worker-stop.v1","audience":"psyche.automation.v1","producerInstance":"…","invocationKey":"…","attemptId":"…","requestDigest":"…","bindingDigest":"…","invocationDigest":"sha256:…","executionId":"psyche-execution:…","role":"digest","assignmentDigest":"sha256:…","nonce":"<that worker's own admission challenge nonce>","issuedAt":"…","integrity":{…},"authentication":{…}}
```

It is signed in the domain `opencoven:coven-psyche-worker-stop:v1`, so neither an admission permit nor a stop for another worker can stand in for it. Its `issuedAt` follows the same format and ten-second freshness as the admission permit. A stop only narrows authority that was already admitted, so it does not need a live grant. The child's stdin stays open until the host reports.

A host that verifies the stop kills that worker and records its termination. It then answers `{"status":"worker_terminated","executionId":"…","role":"…","assignmentDigest":"…"}` and exits with code 4. Only this live answer cancels the stop. It must have exactly these four fields, and they must name the worker this process stopped. In one durable transaction Coven then cancels the attempt, run and occurrence, records the termination in `automation_psyche_terminations_v1` and confirms the stop. The dispatch returns `CANCEL_PENDING`, and replaying the original stop returns `cancelled`. A timeout, a lost or malformed answer, a report for another worker, or any other status leaves the stop `CANCEL_PENDING`. That includes a `worker_terminated` report with any other exit code, or one from a host Coven sent no stop. Reconciliation may report `hostStatus: "worker_terminated"` from a later lookup, but a lookup never confirms a stop. A result the host retained before the stop still wins. Settle it as usual, and the stop then returns `ILLEGAL_TRANSITION`. An earlier host never answers `worker_terminated`, so a stop sent to it confirms nothing.

The producer installs the termination table and its immutable, retained constraints with the first confirmed termination. An earlier producer refuses a store that holds it. An older launcher may report only a startup health timeout after `store-connection-opened`. On builds with startup diagnostics for this refusal, an unrecognized bridge fingerprint records `code=psyche-schema-unsupported` in the recovery log. When that record is available for the same launch, the launcher includes recovery guidance with the health failure. This can indicate an unexpected or incomplete schema as well as a newer one. Preserve the upgraded Coven and Psyche stores together for audit and recovery. Use a compatible build or restore a tested pre-upgrade backup in a separate directory. Never delete the termination table or infer that a missing record authorizes another dispatch.

The four-field reply has no independent signature. Coven trusts the pinned host’s live child channel for the dispatch that wrote the matching signed stop. If preparation fails before the write, the stop stays pending and another quiet interval can retry while the worker runs. Once a write might have occurred, that dispatch cannot send another stop. A later lookup can help diagnose a pending attempt without authorizing settlement.

| Reconciliation disposition | Interpretation and next action |
| --- | --- |
| `permit_withheld` | The original fresh dispatcher recorded its definite refusal before committing a permit. Keep the fenced original attempt and inspect its grant. |
| `indeterminate` | The evidence cannot establish the outcome. An unissued-looking `prepared` backup may predate a real host entry. A host lookup reporting `not_found`, `indeterminate` or `unavailable` cannot establish non-entry. Preserve both stores and the original key. |
| `evidence_conflict` or `issuance_unverified` | The producer and host disagree, or the signed issuance fails verification. Inspect `hostReceiptId`, the original archives and the authoritative producer. Keep divergent copies offline. |
| `result_available` | The pinned host returned the original correlated result. On the authoritative controller, use the existing settlement action with that exact result. |
| `original_signer_unavailable` | The original dispatch key can no longer issue the terminal evidence. Preserve the actual execution and result under their original identities. |
| `verified_receipt` | The retained producer receipt verified against the recorded historical key. Archive the packet, receipt, and independently provisioned pin. |
| `retained_receipt_unverified` | The local receipt ID and original evidence remain retained, but current verification fails. Use the original evidence for investigation and report the current verification outcome. |

The admission journal records `prepared` with the reservation. The fresh dispatch can commit exactly one transition to `withheld` or `issuance_committed`. The latter establishes that the producer durably committed the signed permit before attempting delivery. It leaves host entry uncertain until the host is independently observed. Reconciliation exposes the complete permit’s SHA-256 commitment and verification outcome. It keeps the live challenge and reusable signing material private. Existing v1 packets remain readable with `admission: "unknown"`; upgrading preserves them without manufacturing an issuance record. The first new reservation installs the complete v2 journal transactionally. Partial or incompatible schema declines startup.

For planned key rotation, stop fresh admissions and settle or preserve outstanding attempts first. Export the historical public pin by its exact `keyId` and independently update the consumer’s original pin with the authority’s recorded `validUntil` and `revokedAt`. Add the separately provisioned successor pin for future work. Completed receipts can verify within their original signing window after retirement. Revocation invalidates trust in signatures from that key, including earlier receipts. An outstanding attempt cannot use a successor to finish an original-key receipt. A key-specific pin inspection never creates a replacement key. Calling the original pin action without a key ID retains its current-key provisioning behavior. Bridge actions expose public lifecycle metadata; rotation and revocation remain functions of the controller authority key store.

An offline backup can lack a newer producer or host record. Restore both stores to an isolated location and keep fresh admissions disabled during historical inspection. The absence of an issuance, result or receipt in a snapshot cannot establish continuity or authorize a retry. A live host already retaining a verified receipt prevents a restored producer from minting a second one. Use a verified pre-upgrade backup for a rollback with an older binary, and retain the authoritative upgraded stores for reconciliation.

### Read the original execution’s events

Use `coven.automations.psyche.events.v1` on the owner-local control socket. Supply the original adoption key and execution ID. The daemon invokes the installed, digest-pinned Psyche binary with its owner-provisioned configuration and the original signed packet. Psyche can return three observations in order: `reserved`, `result_available`, and `receipt_verified`. Receipt verification and settlement still use the existing signed terminal receipt.

```sh
jq -n --arg key "$ADOPTION_KEY" --arg execution "$EXECUTION_ID" '{action:"coven.automations.psyche.events.v1",profile:"coven.psyche.invocation.v1",adoptionKey:$key,executionId:$execution,limit:1,reset:false}' | action | jq -e '.result'
```

A limit from 1 to 8 bounds each normal read. The response includes the full acknowledged list in `observations`, its `checkpoint`, and `hasMore`. Repeating the request after a lost reply returns the accumulated prefix. Concurrent readers can receive `REVISION_CONFLICT` and resume with the same request. Coven verifies the stream identity, epoch, event types and sequence before committing progress in SQLite. No event contains the input text or artifact content.

The pinned binary advertises the event page version through its existing host-count command. With an earlier digest-only binary the action returns `CAPABILITY_UNSUPPORTED` and its original digest operations remain available. The UTC day bounds cursor validity. After `CURSOR_EXPIRED`, repeat the request with `reset:true`. Reset rechecks the entire v1 prefix, deduplicates it against the retained checkpoint and refuses a host behind that checkpoint. The separately named optional checkpoint table lets an earlier digest bridge read its original attempts and receipts on rollback. Keep the newer binary for subscription access.

### Propose or approve a protected step on the original digest pair

The opt-in profile `coven.psyche.protected-step.v1` supports one operation, `record-fixture-marker`. The registered Psyche routine declares R3 `state.migrate`, capability `state.mutate`, and exactly one `evidence` scope naming its owner principal, its own automation ID and retention class `authority_evidence_90d`. A proposal-safe definition omits `authority.psycheRequest.parentAdoptionKey`. An executable definition sets `proposalSafe` to false and includes the original two-worker digest pair's adoption key. The worker chooses the local marker destination. The scope accepts no caller-selected path.

Use the owner-local actions below with `profile: "coven.psyche.protected-step.v1"`. Each action name begins with `coven.automations.psyche.protected.` and ends with `.v1`.

| Action | Additional inputs | Result |
| --- | --- | --- |
| `prepare` | `automationId`, `expectedRevision`, new `adoptionKey` | Returns the retained signed proposal or a signed pending request. A protected request requires the original pair's two worker results, the same project, workspace, owner and active familiar, and an unsettled parent. |
| `approve` | Protected `adoptionKey`, original `approvalRef`, `scopeDigest`, `attemptId` | Consumes the single-use owner decision and submits the signed approval to the pinned worker. Success includes the independently observed applied marker and the original decision reference. Duplicate consent is refused. |
| `lookup` | Protected `adoptionKey` | Returns the retained proposal, or the original request and the worker's matching pending or applied observation. |
| `reconcile` | Protected `adoptionKey` | Checks the original worker record. If it is still pending and Coven already committed consent, it can deliver the exact retained approval within its original validity. A matching applied observation returns directly. |

The producer commits the pending request before sending it. Repeat the same prepare command to recover a lost initial response. For a lost approval response, use lookup and then reconcile. Keep ambiguous producer and worker stores for investigation. A held parent can settle only after the worker confirms the exact approved decision and original attempt, graph, lane and step. The producer probes the installed host's protected profile and fresh admission before creating the pending request or consuming consent. The proposal retains a signed Familiar Contract historical-verification binding as identity evidence. The protected marker reuses the original signed embodiment. Neither operation issues a new dispatch-purpose familiar binding.

The first successful protected operation installs a new, exactly fingerprinted SQLite schema generation. The previous Coven binary refuses that upgraded database on startup. For a downgrade, stop both processes, retain the authoritative upgraded databases and use matched pre-upgrade controller and worker backups in isolation with fresh admission disabled. Reopen the authoritative state with compatible binaries to reconcile outstanding work. Original digest and two-worker receipts remain readable by the upgraded binaries.

The original pair receipt attests its two read-only worker results. To establish protected consent and its effect, retain a successful protected lookup whose worker reports `applied` with the same `decisionRef` that Coven derived from the signed, single-use owner approval. A restored producer that lacks the protected request or approval cannot establish this from an ordinary receipt, a worker count, or a pre-upgrade backup. Keep both stores from the same checkpoint and preserve any newer observations when reconciling.

### Recover a protected pair after expiry or owner withdrawal

Select `coven.psyche.protected-step.v2` on the executable routine’s `authority.psycheRequest` and its owner-local protected commands. Configure the installed Psyche worker with the protected-step extension and `[extensions."psyche.automation.protected-close.v1"] enabled=true`. Its `protected-count` reply must advertise `closeProfile: "coven.psyche.protected-close.v1"` before Coven creates a v2 request. Continue using v1 for proposals and existing v1 requests.

The owner-local `coven.automations.psyche.protected.expire.v1` and `coven.automations.psyche.protected.withdraw.v1` actions take the same protected adoption key, approval reference, scope digest and attempt ID as approval. Expiry uses the signed deadline. Withdrawal checks the current owner’s original activation grant and definition revision. Both actions require the original pair and a pending worker record. They can recover with fresh admissions disabled. A successful response contains `status: "closed"`, the signed `packet`, and the worker’s confirmation of its digest, reason and closure time. Exact replay returns the same outcome across restart. Use `reconcile` if the host reply was lost.

Before requesting a worker reservation, Coven durably retains the complete signed v2 approval, Threads consent and signed reservation. It rechecks the original deadline after the worker acknowledges the reservation and before it delivers the executable approval. A reserved step with unknown worker outcome stays held. Closing a never-approved step allows settlement of the original pair with its two read-only results. Its aggregate receipt includes a separately signed `protectedClosure` binding that receipt to the worker-confirmed closure digest. Preserve the receipt, signed closure and both stores for verification.

Keep the authoritative journal under `protected-continuity-v1` alongside the Coven database. Fresh decisions require its positive enrollment for the original database file. A copied database can replay a committed closure with matching worker evidence. To roll back the binaries, preserve the current stores and journal, then open a matched pre-opt-in checkpoint in isolation. Restoring the entire machine, including a historical copy of the continuity journal at the same filesystem identity, lies outside the profile’s recovery guarantee.
