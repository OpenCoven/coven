# Coven Session Artifacts — TECH

**Status:** Draft v1 · 2026-05-26
**Companion to:** [PRODUCT.md](./PRODUCT.md)

## Event-kind enum (closed)

Replace the free-form `events.kind: TEXT` discriminator with a closed enum at the Rust layer. SQLite still stores TEXT for forward compatibility; the Rust side rejects unknown kinds on insert.

```rust
// crates/coven-cli/src/artifacts.rs (new)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Transcript,
    Event,
    Command,
    ChangedFile,
    Verification,
    Handoff,
    Summary,
}

impl ArtifactKind {
    pub fn as_str(self) -> &'static str { /* matches the PRODUCT table */ }
    pub fn from_str(s: &str) -> Option<Self> { /* … */ }
    pub fn redaction_class(self) -> RedactionClass {
        match self {
            ArtifactKind::Transcript | ArtifactKind::Verification
            | ArtifactKind::Handoff   | ArtifactKind::Summary
            | ArtifactKind::Command   | ArtifactKind::Event => RedactionClass::TextRedact,
            ArtifactKind::ChangedFile => RedactionClass::EncryptedArtifactRef,
        }
    }
}
```

`RedactionClass` is the bridge into the trust-layer spec — `insert_event()` calls `kind.redaction_class()` to decide which write path to take.

## JSON shape per artifact

All payloads share two top-level keys:

```jsonc
{
  "schema": "coven.artifact.v1",   // bumps on shape change
  "kind": "transcript",            // ArtifactKind as snake_case
  // ...kind-specific fields below
}
```

### `transcript`

```jsonc
{
  "schema": "coven.artifact.v1",
  "kind": "transcript",
  "role": "user" | "assistant" | "system",
  "text": "<redacted prose>",
  "tokens": { "input": 1234, "output": 567 }   // optional, when harness reports
}
```

### `event` (lifecycle markers)

```jsonc
{
  "schema": "coven.artifact.v1",
  "kind": "event",
  "subtype": "session_start" | "session_end" | "harness_ready"
           | "user_interrupt" | "harness_crashed" | "custom:<id>",
  "detail": { /* free-form, redacted */ }
}
```

`subtype` is enumerated for known markers; `custom:<id>` namespace is allowed for harness extensions. CastCodes lists `custom:*` events without special treatment.

### `command`

```jsonc
{
  "schema": "coven.artifact.v1",
  "kind": "command",
  "command": "cargo test --workspace",
  "argv": ["cargo", "test", "--workspace"],   // post-parse
  "cwd": "/abs/path",                         // already in provenance; duplicated for replay convenience
  "started_at": 1748296800,
  "finished_at": 1748296812,
  "exit_code": 0,
  "stdout": "<redacted>",
  "stderr": "<redacted>",
  "stdout_artifact_ref": null,                // if truncated; ref into sensitive_artifacts
  "stderr_artifact_ref": null
}
```

When `stdout`/`stderr` exceeds 64 KiB (configurable), it routes to `sensitive_artifacts` and the inline field becomes `null` with a `*_artifact_ref`. CastCodes shows the inline text directly; the artifact ref is decrypt-on-demand and Unix-socket-only.

### `changed_file`

```jsonc
{
  "schema": "coven.artifact.v1",
  "kind": "changed_file",
  "path": "crates/coven-cli/src/store.rs",   // project-root-relative
  "action": "created" | "modified" | "deleted" | "renamed",
  "rename_from": null | "old/path",
  "byte_count_before": 12345,
  "byte_count_after": 12890,
  "sha256_before": "abc...",                 // hex; null if action=created
  "sha256_after":  "def...",                 // hex; null if action=deleted
  "pre_artifact_ref":  "<artifact_id>",       // encrypted snapshot
  "post_artifact_ref": "<artifact_id>"        // encrypted snapshot
}
```

Path is project-relative (not absolute) so the artifact is portable. CastCodes never receives the snapshot bodies over TCP — only this JSON. The pre/post hashes let CastCodes render a "size delta" + "did this file change" without decrypting.

### `verification`

```jsonc
{
  "schema": "coven.artifact.v1",
  "kind": "verification",
  "tool": "cargo test" | "tsc" | "eslint" | "bun test" | "<custom>",
  "command": "cargo test --workspace",       // the actual invocation
  "verdict": "pass" | "fail" | "skip" | "error",
  "started_at": 1748296800,
  "finished_at": 1748296830,
  "summary": "112 passed, 3 failed",         // redacted
  "output": "<redacted, truncated>",         // first 8 KiB
  "output_artifact_ref": null,
  "exit_code": 1
}
```

A `verification` always has a verdict. If the harness ran something but didn't declare a verdict, it's a `command`, not a `verification`.

### `handoff`

Schema lives in `coven-handoff-packet`; this event embeds it as the payload (without the outer `schema`/`kind` wrapper duplication — the inner packet has its own `schema: "coven.handoff.v1"`).

```jsonc
{
  "schema": "coven.artifact.v1",
  "kind": "handoff",
  "packet": { /* coven.handoff.v1 packet, see coven-handoff-packet TECH */ }
}
```

### `summary`

```jsonc
{
  "schema": "coven.artifact.v1",
  "kind": "summary",
  "text": "<redacted prose>",
  "verdict": "completed" | "partial" | "blocked" | "abandoned",
  "blockers": ["<redacted>"],                // optional, only when verdict=blocked
  "follow_ups": ["<redacted>"],              // optional
  "tokens_total": { "input": 12000, "output": 3400 }
}
```

`summary` MUST be the chronologically last event in a session. The daemon enforces this on write — if an event arrives after a `summary`, the `summary` row is updated to point at the new tail, and the late event is appended normally. (Rare; usually means the harness emitted a stray log line after declaring completion.)

## Manifest endpoint

`GET /api/v1/sessions/:id/manifest` (Unix socket — TCP-exposed at `/v1/sessions/:id/manifest`, same response shape):

```jsonc
{
  "session": { /* sessions row, redacted-safe fields */ },
  "provenance": [
    { "producer_harness": "claude", "producer_run_id": "abc-123",
      "first_event_at": 1748296800, "last_event_at": 1748296850, "event_count": 42 },
    { "producer_harness": "codex",  "producer_run_id": "def-456",
      "first_event_at": 1748296851, "last_event_at": 1748296900, "event_count": 19 }
  ],
  "artifacts": {
    "transcript":   { "count": 28, "events": [/* { id, created_at, role, preview } */] },
    "event":        { "count": 6,  "events": [/* { id, created_at, subtype } */] },
    "command":      { "count": 12, "events": [/* { id, created_at, command, exit_code } */] },
    "changed_file": { "count": 7,  "events": [/* { id, created_at, path, action, size_delta } */] },
    "verification": { "count": 3,  "events": [/* { id, created_at, tool, verdict } */] },
    "handoff":      { "count": 1,  "events": [/* { id, created_at, packet_summary } */] },
    "summary":      { "count": 1,  "events": [/* { id, created_at, verdict } */] }
  },
  "timeline_cursor": "evt_99999",   // opaque; pass to /events?after_seq= for full timeline
  "schema": "coven.manifest.v1"
}
```

Manifest is a *summary view* — it's small enough for CastCodes to render the session header instantly. Full event bodies come from the existing `/events?after_seq=` endpoint.

## Writing artifacts

Single insertion path:

```rust
// crates/coven-cli/src/store.rs
pub fn insert_artifact(
    &self,
    session_id: &str,
    kind: ArtifactKind,
    provenance: Provenance,        // { harness, run_id, cwd }
    payload: serde_json::Value,
) -> Result<EventId> {
    let policy = privacy::REDACTION_POLICY[kind];
    let (final_payload, ref_to_artifact) = match kind.redaction_class() {
        RedactionClass::TextRedact => (privacy::redact_value(&payload)?, None),
        RedactionClass::EncryptedArtifactRef => {
            // ChangedFile payloads carry pre/post bodies in a special field
            // that's stripped here and routed to sensitive_artifacts.
            let (json, refs) = encrypted_artifacts::route_changed_file(payload)?;
            (json, Some(refs))
        }
    };
    /* insert with provenance, redaction_version, expires_at … */
}
```

Harness adapters (`harness.rs`) translate harness-native event streams into `insert_artifact` calls. There is no other write path.

## Backfill plan

Existing events have free-form `kind` values like `"input"`, `"output"`, `"tool_call"`. A one-time backfill migration maps them:

| Old `kind` | New `kind` |
|---|---|
| `"input"` | `transcript` (role=user) |
| `"output"` | `transcript` (role=assistant) |
| `"tool_call"` | `command` (best-effort; verdict left null) |
| `"exit"` | `event` (subtype=session_end) |
| `"error"` | `event` (subtype=harness_crashed) |

Backfill ONLY rewrites the discriminator and adds `schema: "coven.artifact.v0-backfill"` to flag that the payload wasn't authored under v1 rules. Old `payload_json` content is left as-is — re-redacting old rows is out of scope (they were redacted under the rules of their era; `redaction_version` reflects that).

## Test plan

- **Round-trip tests** per kind: build a synthetic payload, insert, manifest-fetch, assert shape matches schema and provenance is populated.
- **Closed-enum tests:** insert with unknown kind → error at the Rust boundary; SQLite-level injection of an unknown kind → manifest returns it under a synthetic `unknown` bucket without breaking.
- **Manifest stability:** golden-file test of a fixture session's manifest output.
- **CastCodes contract test:** generated TypeScript types from the JSON schemas; CI fails if Rust serialization drifts.

## Dependencies

- `coven-trust-layer` for redaction enforcement at insert and pruning of expired rows.
- `coven-handoff-packet` for the inner packet shape used by `handoff` artifacts.
- `coven-gateway-wire` for the `/v1/sessions/:id/manifest` TCP exposure rules.

## Out of scope for v1

- Cryptographic harness attestation of artifact contents.
- Cross-session artifact deduplication (each session owns its own snapshot rows).
- Streaming manifest updates (CastCodes polls or re-fetches on `/events` cursor advance).


## Familiar reply attribution and continuation

Every client that presents a verified familiar statement MUST resolve its reference through the authority that recorded the reply. The reference MUST identify the durable conversation, exact reply event, originating request and effective author binding. The daemon MUST derive the author from authenticated execution evidence. A display name, caller-supplied author field, role prompt, copied quotation or receipt marker alone cannot establish authorship.

The authority MUST verify the requesting principal's access before returning a reply or accepting a continuation. A successful continuation MUST address the same bound familiar in the same conversation with the cited exchange available after a process restart. When continuation is unavailable, the client MUST disclose that state and MUST require an explicit choice to start a new exchange. Access refusals MUST preserve the confidentiality of the referenced conversation.

Clients MUST distinguish direct quotations, attributed summaries, represented roles, isolated-session output and unverified historical text. A role representation MUST identify the actual speaker. Legacy or unresolvable events MUST remain readable subject to existing access controls and MUST carry no verified-attribution claim. Verified actions additionally require a matching execution receipt identifying the executor and observed result.

Conformance requires exercising an authorized open and reply across two clients and a daemon restart. It also requires refusal of verified status for a copied citation pointing to different text, a mismatched author or parent, and isolated output presented as a continuing conversation. Exercise revoked access, an older daemon, unavailable history and an action claim supported only by a message. A third-party client may emit arbitrary prose; the daemon MUST reserve its verified status for claims it can substantiate.

### Runtime profile `coven.reply_attribution.v1`

This profile is the daemon's implementation of the requirements above. It is additive: no existing route, record or event changes shape. The wire details live in the [API contract](../../docs/API-CONTRACT.md#familiar-reply-attribution).

**Evidence.** The daemon writes one attribution record per exchange or execution event, in the same transaction as the event. The record holds the event id, the owning session, a role (`request` for `input`, `reply` for `output`, `summary` for `cast.summary`, `receipt` for `exit` and `kill`), the SHA-256 digest of the payload as stored, and, for a reply, the `input` event it answers. A reply recorded before any input answers the launch. Records cannot be updated, outlive event pruning and are deleted with their session. Events written before this profile have no record.

**Author.** The author binding is what the daemon recorded when it launched the session: the familiar id, the harness and a digest over both plus the stored execution binding. It is execution evidence. It does not authenticate the principal who asked; that remains with the identity work tracked in #1237. Nothing a client sends changes it.

**Reference.** A reference names the durable conversation (null for an isolated session), the session, the reply event, the originating request, the author binding and the content digest. The daemon mints it. A client stores and forwards it and may add a `representedRole`. A reference proves nothing by itself: every presentation resolves it again.

**Result states.**

| State | Meaning | Verified claim |
|---|---|---|
| `verified` | Record, event, stored text, author, request and conversation all match the reference. | Yes |
| `unverified` | At least one does not. `reasons` names each mismatch. | No |
| `legacy` | The event, or the request it answers, was written before attribution existed and has no record. The text stays readable. | No |
| `unavailable` | The record exists and the event has been pruned. No text is returned. | No |
| refused | The caller has no access, or nothing matches. Both receive the same `404 attribution_not_found`. | No |

**Labels.** Every answer carries the label for what the daemon holds, whatever the reference claimed: `direct_quotation`, `attributed_summary`, `represented_role`, `isolated_session_output` or `unverified_historical_text`. A represented role is echoed beside the recorded author and is never evidence of authorship. Output of a session with no durable conversation keeps `isolated_session_output` and resolves `unverified` when a reference presents it as part of a conversation.

**Access.** The daemon checks access before it parses a request or opens the store. The only access basis the daemon has today is the owner-local transport, so every other caller is refused. A refusal carries no identifier from the request.

**Continuation.** A verified reference to a reply in a durable conversation can be continued. The daemon delivers the prompt to the live session, or resumes the conversation with the same familiar and harness after a restart. It never starts a conversation without the cited history. When it cannot continue, it answers `continuation_unavailable` with a reason, delivers nothing and starts no new exchange. Starting a new exchange is a separate request the client must make on an explicit user choice.

**Actions.** An action claim is verified only against an execution receipt: an `exit` event of the same session whose stored payload still matches its recorded digest and reports a completed run. The answer names the executor (the session's author binding) and the observed result. A claim with no receipt, one that points at a message, and one whose run failed or was killed are `unverified`. A verified action says the run completed; it does not verify the particular deed the text describes. The statement keeps its own state.

**Clients.** Clients call the routes only when health advertises the contract, render the answer and decide nothing. An unknown contract, state or label, a missing author, a refusal and an older daemon are all presented as unverified.

**Conformance evidence.** Each sentence of the conformance paragraph maps to these tests.

| Requirement | Tests |
|---|---|
| Authorized open and reply across two clients and a daemon restart | `reply_attribution_conformance_two_clients_across_a_real_daemon_restart` (`crates/coven-cli/tests/smoke.rs`); `after_a_restart_the_same_conversation_resumes_with_the_same_familiar` |
| Copied citation pointing to different text | `a_copied_citation_pointing_at_different_text_is_not_verified`; `text_changed_after_it_was_recorded_is_not_verified` |
| Mismatched author or parent | `a_mismatched_author_is_not_verified`; `a_mismatched_parent_is_not_verified`; `a_request_from_another_session_is_never_the_parent` |
| Isolated output presented as a continuing conversation | `isolated_output_presented_as_a_continuing_conversation_is_not_verified`; `isolated_output_cannot_be_continued_as_a_conversation` |
| Revoked access | `reply_attribution_conformance_access_that_no_longer_holds_reveals_nothing` (`smoke.rs`); `a_refused_caller_and_an_unknown_reference_get_the_same_answer`; `a_refused_caller_cannot_continue_and_learns_nothing` |
| Older daemon | `an_older_daemon_is_never_asked_to_resolve_an_attribution` (`crates/coven-client/tests/health.rs`); `a_reply_to_a_request_written_before_attribution_is_readable_and_not_verified`; `never asks a daemon with no attribution capability and presents the reply as unverified` (`packages/openclaw-coven/src/attribution.test.ts`); `opening_an_older_store_adds_the_table_once_and_keeps_its_rows` |
| Unavailable history | `a_pruned_reply_is_unavailable_and_shows_no_text`; `a_stale_resume_is_reported_and_starts_no_new_exchange` |
| Action claim supported only by a message | `an_action_claim_supported_only_by_a_message_is_not_verified`; `an_action_is_verified_only_with_the_daemons_own_execution_record`; `an_execution_that_failed_or_was_killed_verifies_no_action` |
| Arbitrary third-party prose earns no verified status | `malformed_and_caller_extended_references_are_rejected`; `a_request_event_is_not_a_citable_reply`; `an_event_that_is_no_part_of_an_exchange_is_not_citable`; `a_request_rewritten_after_it_was_recorded_is_not_verified`; `a_represented_role_names_the_actual_speaker`; `an_answer_this_client_does_not_understand_is_unverified` |

Unqualified test names are unit tests in `crates/coven-cli/src/reply_attribution.rs` and `crates/coven-cli/src/reply_attribution_routes.rs`.

**Limits of this profile.**

- Revocation is exercised as loss of the owner-local transport. Per-principal grants and their revocation do not exist in the daemon; they depend on #1237.
- `GET /sessions/:id`, `GET /sessions/:id/events` and `POST /sessions/:id/input` are unchanged and are not access-checked beyond today's transport rules.
- Only a completed `exit` is a verifying receipt. Tool results and automation receipts are not receipts.
- A reply is attributed per stored `output` event. The daemon does not parse it: one event may hold several harness records, including an echoed prompt. Clients present only what the payload marks as the familiar's output.
- The conversation is read from the session when a reference is resolved. The daemon assigns it when the harness reports its native id.
- Desktop and mobile clients are qualified in their own repositories.
