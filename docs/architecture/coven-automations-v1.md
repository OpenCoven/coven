# Coven Automations Protocol v1 (`coven.automations.v1`)

Status: Proposed implementation contract

Tracks: OpenCoven/coven#855 (this specification), OpenCoven/coven#854 (parent program), OpenCoven/coven#816 (landed foundation)

Machine-readable artifacts: [`spec/coven-automations/v1/`](../../spec/coven-automations/v1/) — JSON Schemas, state machines, capability negotiation, compatibility matrix, golden vectors, and a pinned TypeScript projection.

Current source-pinned implementation status for terminal receipt production,
delivery, SDK verification, and Cave presentation is tracked in the
[Automation receipt delivery map](coven-automations-receipt-delivery.md).

## Normative language

The key words MUST, MUST NOT, REQUIRED, SHOULD, SHOULD NOT, and MAY are to be interpreted as normative requirements.

## Purpose

Turn the internal automation structs and control actions into a stable, independently testable protocol so Cave, the SDK, Psyche adapters, runtimes, and future implementations can consume automations without importing Coven internals or reproducing lifecycle semantics by hand. The protocol is one canonical truth for definitions, occurrences, runs, attempts, authority bindings, receipts, commands, events, and failures.

This document specifies the contract. It does not change schedule authority, familiar identity, or authority semantics: those stay in their canonical layers (see [Implementation boundaries](#implementation-boundaries)).

## Current gap, with code paths

The #816 foundation is a valid v1 Rust implementation, but the public contract is still inferred from implementation. Each gap below cites the code as of this writing:

1. **Definitions are schedule + prompt records.** `RoutineDefinition` (`crates/coven-cli/src/automations/definition.rs`) carries `schemaVersion`, `id`, `name`, `status` (`ACTIVE | PAUSED`), `rrule`, `timeoutMinutes`, `runtime`, `familiarId`, `prompt`, and little else. The legacy `outputTarget` field is explicitly refused until the stable contract has a pinned definition revision and crash-recoverable delivery state machine. There is no revision counter, no integrity digest, no trigger/action unions, no lifecycle beyond two states, no provenance, and no retention policy.
2. **JSON payloads are assembled inside the control action router.** Every wire shape is hand-built in `control_plane.rs` (`automation_list_payload`, `automation_create_payload`, `automation_runs_payload`, ... at `crates/coven-cli/src/control_plane.rs`), so the router is the only specification of the payloads.
3. **Domain failures are not machine-typed.** The control router now distinguishes payload success from failure before constructing an accepted event, but `rejected_action` still exposes only an unversioned free-form `reason` string and HTTP 400. Clients cannot branch on stable automation error codes or a versioned error envelope.
4. **No revision/adoption model.** `update_definition` (`crates/coven-cli/src/automations/store.rs`) mutates the row in place; nothing records which revision a caller expected, and `intentId` on control actions (`control_plane.rs`) is echoed, never adopted, stored, or replay-checked.
5. **No versioned event envelope or replay reducer.** `ControlEvent` (`control_plane.rs`) has `kind/action/origin/intentId/payload` but no schema version, no event id, no per-stream sequence, and no timestamps; there is no changefeed at all — Cave polls list/get endpoints.
6. **Lifecycle semantics are stringly typed and partial.** Occurrences distinguish `scheduled` from `manual` sources, but states remain free strings (`'planned'/'claimed'/'running'/'succeeded'/'failed'/'skipped'` in `crates/coven-cli/src/automations/occurrences.rs`). Settlement terminal states are exactly `[succeeded, failed]` (`OCCURRENCE_TERMINAL_STATES`), stale planned fences collapse to `skipped`, and lease recovery maps straight to `failed` with reason `lease expired` (`recover_expired_leases`). There are no eligible/dispatching/recovering/cancelled/timed_out states, no run state machine beyond `status` strings, and no attempt object at all — only an `attempt` counter incremented by claim (`claim_due_occurrence`).
7. **No receipts, no digests, no integrity anywhere** in the automations module; run outcomes are ledger rows (`automation_runs.log_json`, `exit_code`) with no tamper-evident summary.
8. **Capability negotiation is intentionally partial.** `capabilities()` (`control_plane.rs`) advertises the exact packaged `capabilities.json` profile on the `coven.automations` catalog entry, and adopted `definition.create.v1` / `definition.revise.v1` commands perform negative negotiation before deserializing the current definition model. The accepted control-action body is still the flat #816 `RoutineDefinition` compatibility shape; richer `AutomationDefinition` trigger/action/policy objects are inspected only far enough to return a typed unsupported-variant refusal and are not accepted or persisted by this slice.
9. **Adoption-key gaps.** Run and occurrence ids are wall-clock derived (`fresh_id`, `crates/coven-cli/src/automations/runner.rs` — `format!("{prefix}-{millis}")`), so a retried `coven.automations.run` command can create a second occurrence/run rather than replaying the first outcome.

## Contract profile and versioning

- The wire contract profile is the string `coven.automations.v1`, carried as `schemaVersion` on every object (`spec/coven-automations/v1/protocol-version.json`). While the profile remains proposed, each source-bound bundle is an immutable revision; historical bundle digests are never reused for changed content. Once the profile is marked production-ready, incompatible changes require a new major profile.
- Contract version is separate from implementation/release version: envelopes carry the producer's `implementationVersion` alongside the contract profile, and clients MUST NOT infer semantics from release versions.
- Unknown profiles fail closed with `SCHEMA_VERSION_UNSUPPORTED` (`coven.automations.v0` and future `coven.automations.v2` are both refusals — golden vectors pin both).
- Additive evolution rules and per-field change classes are machine-readable in `compatibility-matrix.json`; see [Compatibility and evolution](#compatibility-and-evolution).

### Runtime Authority companion profile

Runtime Authority is negotiated separately as
`coven.automations.authority.v1`; it is not implied by base-v1 support and does
not change the base profile. Its artifacts live under
[`spec/coven-automations/authority/v1/`](../../spec/coven-automations/authority/v1/).

The companion envelope travels under the exact key
`AutomationRun.extensions["coven.automations.authority.v1"]`. A generic
`coven.automations.v1` consumer preserves that value as opaque JSON and never
interprets it. A Coven deployment claiming Runtime Authority conformance must
also advertise `automations.runtime-authority.v1`, require the companion on
each authoritative `AutomationRun`, validate and independently verify it, and
fail closed when it is absent, malformed, stale, replayed, mismatched, or
unverifiable.

The run projection is an immutable `AutomationExecutionBinding`; the receipt
projection is minimized `AutomationReceiptAuthorityEvidence`. Because the
frozen base-v1 receipt schema has no `extensions` member, receipt evidence is a
receipt-correlated sidecar in the run's authority extension rather than a new
field on the base receipt. The sidecar is nullable only before settlement; a
terminal base receipt requires evidence carrying its authenticated digest and
exactly matching the binding's authority decision. Both preserve the base
automation/occurrence/run/attempt correlation. Neither may include raw
credentials, prompts, memory content, familiar declaration bodies, or
unrestricted filesystem paths. Authority semantics remain owned by Familiar
Contract and Coven Threads; Coven binds their pinned evidence to its own
scheduler/runtime anchors.

Per-run approvals remain single-use. A bounded-recurring Threads grant instead
pins its grant id, maximum use count, occurrence prefix, prior usage count, and
the current dispatch consumption tuple. It may be reused only while
`priorUses < maxUses`, only for an occurrence matching the signed prefix, and
only with `usageNumber == priorUses + 1`; replay of the same request, decision,
occurrence, run, attempt, and fence tuple fails closed.

Capability-set fields are mathematical sets serialized as unique arrays.
Their per-object array order remains authenticated by JCS, while semantic
correlation between trusted state, the binding, receipt evidence, and runtime
descriptors is order-insensitive. Approval consumption request/decision
digests and occurrence/run/attempt/fence anchors must exact-match the signed
authorization and base dispatch.

Authority chronology is
`issuedAt <= validFrom <= decisionTimestamp <= dispatchNow < validUntil`.
`validUntil` is exclusive. Familiar verification must be at or before both the
decision and dispatch, and its age at dispatch may equal but not exceed the
signed trusted freshness bound (at most 300 seconds in this profile). The
authority value must also be valid I-JSON: unpaired UTF-16 surrogates in any
nested string or object key are rejected before schema validation and RFC 8785
canonicalization.

Replay state is evaluated at the relevant lifecycle boundary. Pre-dispatch
validation rejects any nonce, adoption key, per-run approval id, or recurring
consumption tuple already committed by a dispatch. Terminal verification does
the inverse evidence check: each committed index must be present, and one
unambiguous ownership record must exactly match the signed binding, occurrence,
run, attempt, fence, nonce, adoption key, and approval consumption. This lets a
legitimate completed run remain verifiable without allowing the same authority
to authorize another dispatch. Exact attempt identifiers and single-use
human/protected-owner approval identifiers are ownership keys; unrelated
bounded-recurring history is not conflicting solely by approval identifier.

The companion has two executable validation projections without dispatch
integration. The Node conformance validator owns portable vectors and
advertisement checks. The Rust projection under
`automations/contract/authority.rs` parses the closed profile, verifies its JCS
digest and receipt correlation, and requires a narrow
`AuthorityEvidenceVerifier` for deployment-owned Familiar, Threads, replay,
approval, runtime, and signature evidence. Runtime Authority never falls back
to base-v1 string references: absent adapters return
`AUTHORITY_ADAPTER_MISSING`, absent trusted state returns
`AUTHORITY_TRUSTED_STATE_UNAVAILABLE`, and generic base consumers continue to
preserve unknown extensions without interpretation.

## Data model

All objects are JSON per draft 2020-12 schemas under `spec/coven-automations/v1/`, with `additionalProperties: false`: unknown fields fail closed, and optional, non-semantic data travels only in the explicit `extensions` bag (keys `x-*` or reverse-DNS; preserved on round-trip, never interpreted until promoted by a new profile).

### `AutomationDefinition`

Specified by `automation-definition.schema.json`. Field groups (all required unless noted):

- `automationId` — stable identity, charset `[A-Za-z0-9._-]`, 1..=96 chars, matching the #816 validator in `definition.rs` (`AUTOMATION_ID_MAX_CHARS`).
- `revision` — monotonic integer, starts at 1, incremented by exactly one per accepted mutating command.
- `integrity` — SHA-256 over the RFC 8785 (JCS) canonical serialization of the definition body with the `integrity` member removed (`common.schema.json#/$defs/digest`). The digest pins what a revision means; receipts and occurrences pin it so history stays verifiable even if the definition store is later revised or lost.
- `schemaVersion` — the constant `coven.automations.v1`. The #816 numeric `schemaVersion: 1` is the pre-contract encoding (see [Migration](#migration-from-816)).
- `lifecycleState` — `draft | paused | active | disabled | invalid` (tombstoning is a deletion marker, not a state; see below).
- `display` — `name` (required, 1..=160), optional `description`, `tags`.
- `trigger` — exactly one versioned union. v1 ratifies `schedule` only (scoped RRULE per `crates/coven-cli/src/automations/rrule.rs`: `FREQ=DAILY|WEEKLY`, optional `BYHOUR`, optional `BYDAY` for weekly; anything else is refused at validation). The union admits future variants as new branches in future profiles without redefining v1 fields, and consumers reject unknown variants via capability negotiation.
- `trigger.schedule.timezone` — canonical `utc` or an exact IANA TZID validated by the Rust authority. Legacy `local` is compatibility input only: create, revise, and import resolve it before persistence, while existing rows migrate through an explicit revision ledger and a `definition.revised` event so historical occurrence/run pins remain unchanged. On Unix, Coven preserves the effective legacy clock by honoring `TZ` only when it names `utc` or an exact IANA TZID; POSIX rules, zone-file paths, malformed values, and non-UTF-8 values fail closed instead of silently binding the unrelated host zone. Without `TZ`, the platform must prove its system IANA zone. Before mutation, every non-null stored definition digest must match the JCS digest of the exact stored JSON; mismatches fail closed rather than blessing altered history. The definition revision, ledger record, and event append commit as one full-batch transaction; standalone migration acquires `BEGIN IMMEDIATE`, while store initialization uses a savepoint inside its existing immediate transaction. If timezone proof fails, digest verification fails, or any later migration step fails, the batch rolls back explicitly. Spring-forward gaps skip nonexistent wall times; fall-back folds select the first occurrence (the earlier UTC instant).
- Schedule revisions are future-only: the current revision's `updatedAt` is the lower planning bound. Revision writes clamp that timestamp against both the previous definition timestamp and the automation event-stream head, so a backward wall-clock jump cannot move revision or event time backward. Current-revision fences match both revision and definition digest to prevent backward-clock duplicates without attributing unverifiable reused-id history to a new definition; older-revision fences retain history and block an exact duplicate slot through the durable uniqueness fence, but do not globally advance the new revision's cursor or suppress unrelated future slots.
- `conditions` — zero or more; v1 defines zero variants (the slot is a boolean-false schema), so any value fails validation until a future profile adds branches.
- `action` — exactly one versioned union. v1 ratifies `familiarInvocation` (non-empty `prompt`, optional `cwd`), mirroring the #816 prompt requirement and the runner's no-cwd failure rule.
- `binding` — `familiarBindingPolicy: "exact"` plus `familiarId` and the authority/approval policy reference. Exact binding is the only v1 policy: the familiar recorded at activation is the familiar every run binds; rebinding requires a new revision.
- `runtimeRequirements` — `runtimeId` + capability keys + optional model (required for active/paused/disabled definitions; the #816 `runtime` field maps to `runtimeId`, default `coven-code`).
- `policies` — `timeout.perRunMinutes` (1..=44640, as `definition.rs`), `retry` (max attempts 1..=10, backoff policy, retryable failure classes), `concurrency.overlap: forbid` (the #816 `RoutineOverlap::Forbid`), `misfire.disposition: latest` (the #816 `RoutineMisfire::Latest`), `delivery` (optional atomic `outputTarget` — commit only after a completed, verified run, per `definition.rs`), and `retention` classes for occurrence history, run logs, and receipts.
- `provenance` — creator principal, creation/update timestamps, optional `importedFrom` legacy-source marker. The #816 Codex import names its source `codex-automation-toml` (the same string `legacy.import.v1` accepts as `source`). Neither Codex importer in `import_legacy.rs` populates `provenance`: both record the marker as `payload.importedFrom` on the `definition.imported` event they append, so the import origin of a stored definition is read from that event, not from the definition body.
- `activation` — optional `effectiveFrom`/`effectiveUntil` window; outside the window the definition behaves as paused without a lifecycle change.

### `AutomationOccurrence`

Specified by `automation-occurrence.schema.json`.

- `occurrenceId`, `automationId`, `automationRevision` (exact revision pinned forever).
- `triggerIdentity` (`schedule.slot` with `rruleRef`, or `manual.request` with requester) and the canonical `occurrenceKey`: `automationId@scheduledFor` for slots — this is the wire projection of the idempotent planning fence `UNIQUE(automation_id, scheduled_for)` (`crates/coven-cli/src/automations/occurrences.rs`), and `automationId@manual-<adoptionKey>` for manual runs.
- `scheduledFor` / `observedAt` / `eligibleAt` timestamps.
- `fence` — monotonic `generation` per occurrence plus claimant and lease expiry; the contract-level form of the lease columns and `attempt` counter in `occurrences.rs`.
- `state` + `stateReason` — the occurrence state machine (below).
- `misfireDisposition` — `collapsed_to_latest` records the #816 misfire-latest collapse (`plan_latest_due_occurrence` walks forward from the later of creation time and the latest fenced slot and fences exactly one slot; `occurrences.rs`).
- `claimMetadata` (bounded lease 1..=1440 minutes, per `claim_due_occurrence`).
- `activeRunRef` — present while exactly one accepted run owns the fence generation.
- `cancellation` — request vs acknowledgment vs reconciliation timestamps (cancellation is a request until acknowledged or reconciled).
- `recovery` — evidence class and resolved disposition for the recovering/recovery_required path.
- `eventWindow` — first/last sequence of the occurrence's authoritative stream, so readers can resume without gaps.

### `AutomationRun`

Specified by `automation-run.schema.json`.

- `runId`, occurrence correlation (`occurrenceId`, `automationId`, `automationRevision`).
- `binding` — the exact familiar, the exact principal/authority/approval (references only; authority semantics live in the canonical authority layer), and the exact runtime descriptor/capabilities observed at dispatch. These are frozen at acceptance; retries change attempts, never the run's bindings.
- `state` — `accepted | running | succeeded | failed | cancelled | timed_out | ambiguous`.
- `attemptCount` (monotonic) and `currentAttemptId` while unsettled.
- `terminalDisposition` (required when terminal) with outcome and failure class.
- `delivery` (none/pending/committed/refused/rolled_back; `committed` only after a completed, verified run — the #816 atomic output rule), artifact references, `resultDigest`.
- `receiptRef` — the receipt recording this run's disposition.
- `startedAt` (required) and `finishedAt` (required when terminal — schema-enforced).

### `AutomationAttempt`

Specified by `automation-attempt.schema.json`.

- `attemptId`, `runId`, `occurrenceId`, monotonic `attemptNumber` (never reused within a run).
- `adoptionKey` — workers adopt by key; replays return the same attempt instead of creating a second one.
- `priorDisposition` — required when `attemptNumber > 1`: every retry names the attempt and outcome it retries (`failed | timed_out | ambiguous | cancelled`).
- `dispatchFence` — the occurrence fence generation plus a dispatch generation guarding double dispatch.
- `workerCorrelation` — worker id and the single bound `sessionId`; a second session bind on one attempt is `ILLEGAL_TRANSITION`, never a silent overwrite.
- `retryClassification` — initial / automatic_retry / operator_retry / operator_recovery, with the eligible-classes snapshot.
- `leaseObservations` — heartbeat evidence; expired evidence moves work to recovery and can never be reinterpreted as success.
- `outputCursors` — event/log cursors a resuming worker continues from without re-emitting.
- `state` — `adopted → dispatching → started → observing → succeeded | failed | cancelled | timed_out | ambiguous`. `ambiguous` is terminal for the attempt (see state machines).

### `AutomationReceipt`

Specified by `automation-receipt.schema.json`. Immutable and versioned; written once, never revised.

- Pins `definitionDigest` (the revision's digest), the occurrence fence generation, run, attempt, exact identity, authority/approval, and runtime.
- `exercisedCapabilities` and `sideEffectClass` (`none → local_read → local_write → external_read → external_mutation → irreversible_external_mutation`), which drive whether ambiguous work can be resolved as `failed_deterministic`.
- `outcome` with partial failures and recovery disposition; timestamps; `producer` identity.
- `integrity` — digest over the canonical receipt body plus an `authentication` marker (`none | producer-hmac | cosign`); unauthenticated receipts are integrity-checked but not provenance-proof, and consumers MUST surface the distinction.
- `privacy` — classification and retention.

When Runtime Authority is advertised, the authority extension on the
correlated `AutomationRun` contains the separately validated receipt-evidence
sidecar after settlement. The frozen base receipt remains unchanged. Base
consumers still treat the run extension as opaque and do not gain Runtime
Authority conformance merely by retaining it.

## Lifecycle semantics (state machines)

Machine-readable source of truth: `spec/coven-automations/v1/state-machines.json`. Clients do not author state; transitions are committed by command handlers or the scheduler, never by arbitrary client writes.

### Occurrence

```text
planned -> eligible -> claimed -> dispatching -> running
    -> succeeded | failed | cancelled | timed_out | recovery_required

planned/eligible -> skipped | superseded | cancelled
claimed/dispatching with expired evidence -> recovering -> failed | recovery_required
recovery_required -> failed | dispatching (explicit operator recovery)
recovery_required -> failed (scheduler: terminal session evidence after an ambiguous stop)
```

Terminal: `succeeded, failed, cancelled, timed_out, skipped, superseded`. Non-obvious ratifications:

- `dispatching -> failed` exists for deterministic pre-side-effect launch refusals (`launch_refused`); without it, every refused launch would be ambiguous, which is wrong — the #816 runner already treats a launch error as a recorded failure with a reason (`runner.rs`).
- `recovering` is automatic reconciliation in progress; `recovery_required` needs an explicit operator command to open work. `recovery_required` is deliberately **not terminal**. Its operator exits are `failed` (operator determines no side effects were possible) or `dispatching` (operator-approved recovery attempt, which creates a new attempt carrying `priorDisposition: ambiguous`).
- The scheduler has one exit of its own, `terminal_evidence_after_ambiguous_stop` (ratified for #1461). A stop whose outcome was lost leaves the latest attempt `ambiguous` and the occurrence `recovery_required`. Once that attempt's session has durable terminal evidence, nothing is still running for an operator to contain. The scheduler then settles the run and the occurrence `failed`, releases the stop fence, and opens no work. It waits while a run cancellation for the attempt is still `requested` or `stopping`, so that command can adopt its result. Settling `failed` never retries the ambiguous attempt, so `ambiguous-never-auto-retried` holds. Without this exit, every lost-stop crash window would wait for the owner.
- An expired `timeout` stop fence is not a lost stop (ratified for #1489). The timeout takes its fence only from a live session after the deadline, so whatever ended the session behind it ended it after the deadline. Settlement applies the deadline rule, as with no fence: the attempt `timed_out`, the run and occurrence `failed`, and the fence released in the same transaction. It does so only where holding the run for recovery would have succeeded (exactly one active attempt on the fenced session, an occurrence still claimed, running or awaiting recovery) and the run's deadline can be read; any other shape keeps the unknown-stop path and its refusals. Expired `recovery` and cancellation fences still record an unknown stop.
- `skipped` vs `superseded`: skipped means policy disposed of the slot (overlap forbid, paused, invalid); superseded means a newer definition revision replaced this one before it was claimed.

### Attempt

```text
adopted -> dispatching -> started -> observing
    -> succeeded | failed | cancelled | timed_out | ambiguous
```

`ambiguous` is terminal for the attempt (dispatch sent but no deterministic ack, or evidence lost). The occurrence carries the recovery; the attempt never re-opens. `dispatching -> failed` covers deterministic launch refusal; `dispatching -> ambiguous` covers unconfirmed dispatch.

The native Rust runner persists this model in `automation_attempts`. The first
dispatch opens attempt 1 before runtime side effects; retries append a new row
with a deterministic adoption key, the prior attempt number/disposition, the
claim fence generation, and a persisted `not_before`. A terminal attempt row
cannot be updated or deleted. `coven.automations.runs` includes the attempt
ledger, and `coven.automations.health` exposes the current retry wait and
configured attempt bound. The run also stores the exact validated definition
JSON beside its revision and digest, so restart recovery and later attempts use
the accepted policy/binding even if the live definition is revised.

Automatic retry is deliberately narrower than a generic launch error:

- `runtime_unavailable` is reserved for pre-ownership I/O evidence such as a
  missing or unreachable runtime.
- `transient_dispatch` is reserved for pre-ownership interruption, queue
  backpressure, or timeout evidence.
- `lease_expired` is retried only when the containment receipt proves no
  process started. Lease age alone is not sufficient.
- Unknown launch failures settle as `launch_refused`. Any path that established
  or may have retained runtime ownership remains nonterminal or ambiguous and
  never auto-retries.

Backoff is durable and restart-safe. `none` is immediately eligible, `fixed`
uses the configured delay, and `exponential` uses deterministic full jitter
derived from the run id and next attempt number. Delays begin when the
pre-ownership failure is observed, not when dispatch began. The ceiling is
capped at one day. The scheduler will not claim the retry before `not_before`,
and overlap protection continues to block every other occurrence while the
same run waits. The original per-run wall-clock deadline includes retry
backoff: expiration atomically fails the occurrence and run and terminalizes
the pending attempt without launching another runtime session.

When a configured retryable class exhausts `maxAttempts`, Coven terminally
fails the run and occurrence and records `automation_retry_state` quarantine.
Quarantined definitions do not plan, claim, or accept manual runs. Health
reports the exhaustion count, failure class, reason, and quarantine timestamp;
the explicit `coven.automations.unquarantine` control action releases it.

### Run

```text
accepted -> running -> succeeded | failed | cancelled | timed_out | ambiguous
```

`accepted` commits before any consequential side effect. A run spans its attempts: retry/recover increments `attemptCount` and swaps `currentAttemptId`; terminal `terminalDisposition` is written exactly once.

#### Postconditions (coven#1818)

Exit code 0 means only that the runtime stopped cleanly. A flat `RoutineDefinition` can declare what a successful run leaves behind:

```json
"postcondition": {
  "kind": "file",
  "path": "{cwd}/memory/dreaming/days/{localYesterday}.md",
  "mustMatchLines": [
    "^<!-- coven:dream:v1 date={localYesterday} status=(dreamed|no-input) -->$",
    "^generatedAt: *\\S"
  ],
  "modifiedDuringRun": true,
  "acceptLeftAsWritten": true
}
```

- `kind` is `file`, the only kind so far. Unknown members are refused.
- `path` is required and at most 1024 characters. After substitution it must be rooted and must not contain a `..` component.
- `mustMatchLines` lists at most 16 regular expressions of at most 512 characters each. Each must match at least one line of the file.
- `modifiedDuringRun` requires the file's modification time to be no earlier than the run's `started_at`, less 2 seconds for coarse filesystem clocks.
- `acceptLeftAsWritten` requires `modifiedDuringRun`. It waives the time check when the session's final output line is exactly `left as written <resolved path>`.
- `path` and the patterns can use these placeholders:
  - `{cwd}`: the routine's `cwd`, which must then be set.
  - `{localToday}` and `{localYesterday}`: the run's start date and the day before it, in the routine's timezone, as `YYYY-MM-DD`.
- Inside a pattern, a substituted value matches literally. `path` refuses any other `{name}` placeholder.

Plain settlement checks the postcondition from the run's pinned definition revision, so revising the routine mid-run neither adds nor removes it. The check runs only when the session completed with exit code 0 before its deadline. In order:

1. If any line of the clean session output starts with `Not logged in`, the run is `blocked: the runtime is not logged in`.
2. If the final non-empty output line starts with `failed:`, the run is `postcondition_unmet: the final output line reports failure`.
3. If the file is missing, unreadable, larger than 4 MiB, lacks a required line, or wasn't modified during the run (and wasn't waived), the run is `postcondition_unmet: <what is wrong>`.

Terminal escape sequences are removed and lines are trimmed before matching. An unmet postcondition settles the attempt `failed` with that reason, exactly like a non-zero exit. Before the deadline it is held for an operator retry. After the deadline the run and occurrence settle `failed`, and the reason remains on the attempt. `blocked` is a reason prefix, not a run status.

Routines without a postcondition keep exit-code success, whatever their output says. A routine that declares `authority` cannot declare a postcondition yet, because Runtime Authority runs settle from their verified terminal evidence. The unversioned `coven.automations.create` and `coven.automations.update` refuse a non-null `postcondition` rather than drop it, as they do `authority`. Declare it with `definition.create.v1` or `definition.revise.v1`.

### Definition

```text
draft -> paused -> active -> paused | disabled | invalid | tombstoned
disabled -> paused (explicit re-enable only)
invalid -> paused (after a repairing revise) | tombstoned
tombstoned (terminal)
```

`draft` replaces the #816 implicit "created PAUSED" default (every import lands in `draft` until validated and explicitly paused/activated). Tombstoning is a deletion marker on the definition plus retention of all history.

### Invariants

`state-machines.json` carries the machine-readable form. The ten normative invariants, each traceable to a current-code motivation:

1. **Command adoption commits before consequential side effects** — closes the gap where `coven.automations.run` launches before any adoption record exists (`runner.rs` fences and launches in one call with no command record).
2. **One occurrence fence cannot own two accepted runs** — generalizes the compare-and-set claim in `claim_due_occurrence` (`occurrences.rs`) from claiming to acceptance.
3. **One attempt cannot bind two runtime sessions** — a second bind is `ILLEGAL_TRANSITION`, never an overwrite.
4. **Terminal states do not regress** — #816 already enforces a weak form (`settle_occurrence` only settles claimed/running; `record_run_finish` only finishes `running` rows); the contract ratifies it for every state.
5. **Absence of runtime evidence cannot become success** — #816's `run_routine_now` marks `succeeded` on a bare `launch_session` ack with no completion evidence (`runner.rs`); under the contract that launch ack is `dispatching -> started`, and settling `succeeded` requires verified evidence.
6. **Cancellation is a request until acknowledged/reconciled** — typed `CANCEL_PENDING` while a running attempt has not acknowledged.
7. **Retry creates a new attempt and never rewrites the prior attempt** — attempts are immutable after settling.
8. **Ambiguous mutating work is not automatically retried** — only `occurrence.recover.v1` with an explicit operator determination opens work after `ambiguous`.
9. **Definition revision changes never rewrite historical occurrences/runs** — every record pins `automationRevision` + definition digest.
10. **Deleting a definition tombstones it without erasing required history** — replaces `delete_definition`'s hard `DELETE FROM automation_definitions` (`store.rs`), which erases identity while leaving orphan occurrences.

## Commands, idempotency, and revision semantics

Specified by `command-envelope.schema.json`. Every command is an envelope:

```json
{
  "schemaVersion": "coven.automations.v1",
  "command": "definition.revise.v1",
  "adoptionKey": "adopt:revise-daily-notes-0002",
  "expectedRevision": 2,
  "origin": { "principal": { "principalId": "principal:tim" }, "channel": "sdk" },
  "intent": { "statement": "Move the daily notes slot to 10:00." },
  "payload": { "definition": { } }
}
```

- **`adoptionKey` (required):** the stable request/adoption key. First commit wins; the key is stored with the committed outcome. A repeat with the same key returns the first committed outcome unchanged (`outcome: "replayed"` with `replay.firstCommittedAt`) — identical bytes, no second event, no second revision. The sole compatibility exception is an exact replay of an older v1 create/revise `VALIDATION_FAILED` response: the authority replaces legacy message, details, and adoption data with the static privacy-safe envelope in the same transaction, preserving `currentRevision` when present. A repeat with the same key but different command/payload is `ADOPTION_REPLAY_MISMATCH` (409) carrying what the key actually committed, so callers reconcile instead of guessing. Recommendation: keys are caller-chosen ULIDs; handlers may derive per-attempt keys deterministically (`adopt:<runId>:<attemptNumber>`).
- **`expectedRevision`:** required for `definition.revise/activate/pause/disable/tombstone`, forbidden otherwise (schema-enforced). Commit happens only when the stored revision equals `expectedRevision`; mismatch returns `REVISION_CONFLICT` (409) with `currentRevision`, committing nothing.
- **`origin`:** authenticated principal, channel, authentication class, requested-at, correlation id. Transports that cannot authenticate must refuse upstream; the envelope records, never decides.
- **`intent.statement`:** explicit human-authored intent, recorded on events and receipts.

Command catalog (all names versioned in the envelope): create, revise, activate, pause, disable, tombstone; run now; cancel occurrence/run/attempt; retry with explicit prior disposition; recover with explicit evidence determination; list/get/history/health; events read/subscribe; legacy import. The response is one of `committed`, `replayed`, `rejected` — with `result` only on committed/replayed and `error` only on rejected.

### Executable command matrix

This producer does not implement the whole catalog. `automations/command_matrix.rs` records the executable status of every command in `command-envelope.schema.json`, and tests hold it to the schema, the advertised capability actions, dispatch, and this table. An **implemented** command is dispatched and advertised as `coven.automations.<command>` over the control-action wire, which carries `adoptionKey`, `expectedRevision` and the command's own fields as flat top-level members rather than the envelope above. A **compatibility-only** command is refused under its versioned name; the listed unversioned action covers part of it but takes no caller `adoptionKey` or `expectedRevision` (legacy mutations derive their adoption key, as described below). An **unsupported** command has no implementation. Both refusals return `CAPABILITY_UNSUPPORTED` before any adoption, definition, occurrence, run, attempt or event write, and neither versioned name is advertised. The producer also advertises the versioned diagnostic reads `receipt.get.v1`, `scheduler.status.v1`, `occurrence.list.v1`, `occurrence.leases.v1`, `occurrence.get.v1`, `run.get.v1`, `occurrence.history.v1`, `schedule.preview.v1` and `run.reconcile.preview.v1`, which sit outside the command enum.

| Command | Status | Versioned action or legacy coverage |
| --- | --- | --- |
| `definition.create.v1` | implemented | `coven.automations.definition.create.v1` |
| `definition.revise.v1` | implemented | `coven.automations.definition.revise.v1` |
| `definition.activate.v1` | implemented | `coven.automations.definition.activate.v1` |
| `definition.pause.v1` | implemented | `coven.automations.definition.pause.v1` |
| `definition.disable.v1` | implemented | `coven.automations.definition.disable.v1` |
| `definition.tombstone.v1` | implemented | `coven.automations.definition.tombstone.v1` |
| `occurrence.runNow.v1` | implemented | `coven.automations.occurrence.runNow.v1` |
| `occurrence.cancel.v1` | implemented | `coven.automations.occurrence.cancel.v1` |
| `run.cancel.v1` | implemented | `coven.automations.run.cancel.v1` |
| `attempt.cancel.v1` | implemented | `coven.automations.attempt.cancel.v1` |
| `attempt.retry.v1` | implemented | `coven.automations.attempt.retry.v1` |
| `occurrence.recover.v1` | implemented | `coven.automations.occurrence.recover.v1` |
| `definition.list.v1` | implemented | `coven.automations.definition.list.v1` |
| `definition.get.v1` | implemented | `coven.automations.definition.get.v1` |
| `run.history.v1` | implemented | `coven.automations.run.history.v1` |
| `definition.health.v1` | implemented | `coven.automations.definition.health.v1` |
| `events.read.v1` | implemented | `coven.automations.events.read.v1` |
| `events.subscribe.v1` | implemented | `coven.automations.events.subscribe.v1` |
| `legacy.import.v1` | implemented | `coven.automations.legacy.import.v1` |
| `mission.submit.v1` | implemented | `coven.automations.mission.submit.v1` |
| `mission.get.v1` | implemented | `coven.automations.mission.get.v1` |
| `mission.cancel.v1` | implemented | `coven.automations.mission.cancel.v1` |
| `mission.recover.v1` | implemented | `coven.automations.mission.recover.v1` |

#### Command envelope over the control-action wire

`coven.automations.command.v1` carries a spec `commandEnvelope` on the control-action wire as `{ "action": "coven.automations.command.v1", "envelope": { ... } }`. The envelope is validated as a typed `CommandRequest` (schema version, command name, adoption key, `expectedRevision` exactly where required, origin, intent and the command's payload), translated onto the producer's existing adapter for that command, and answered with a spec `commandResponse` in `result`. That response is validated in tests against `command-envelope.schema.json#/$defs/commandResponse`. Commits, replays, rejections and events all come from the same adapter as the flat action. Except for run-now and run cancellation, compatible request bodies replay identically on either wire. Run-now envelopes retain the immutable first dispatch result, while the flat API projects current state; their adoption digests are separate. Run cancellation also has separate request identities: the envelope resolves a run ID into a retained attempt/session binding, while the flat action requires explicit correlation. Reusing a run-now or run-cancel adoption key across its envelope and flat request shapes is `ADOPTION_REPLAY_MISMATCH`. A rejection is `outcome: "rejected"` with the typed error, never an accepted wrapper around a failure.

The envelope translates:

- the adopted mutations `definition.create.v1` and `.revise.v1` with rich bodies (below), `definition.activate.v1`, `.pause.v1`, `.disable.v1`, `.tombstone.v1` and `legacy.import.v1`;
- run controls `occurrence.runNow.v1`, `attempt.retry.v1`, `occurrence.recover.v1`, `occurrence.cancel.v1`, `attempt.cancel.v1` and `run.cancel.v1`, through the existing Rust executors;
- the queries `definition.list.v1`, `definition.get.v1`, `definition.health.v1`, `run.history.v1`, `events.read.v1` and `events.subscribe.v1`. Queries answer `outcome: "committed"` on every request; their adoption key is echoed but not stored.

The envelope refuses with `CAPABILITY_UNSUPPORTED`, before any write:

- the matrix's unimplemented commands;
- any payload field the adapter does not implement: list `limit`, `cursor` or a `lifecycleState` other than `all`; get `revision`; tombstone `reason`.

Cancellation remains a request until acknowledged or reconciled. A pending stop returns a typed refusal; its first terminal result is `committed`, and subsequent replay retains that result and its persisted timestamp. The run-cancel envelope binds its exact run, attempt and session transactionally before stopping work. Replay never resolves a later attempt, including after recovery. Invalid retained terminal evidence fails closed. Existing Runtime Authority requirements and refusals remain enforced.

A malformed envelope is `VALIDATION_FAILED` and is not adopted. `origin.channel` and `origin.correlationId` are recorded on the committed event; like every caller-supplied identity field they grant nothing. The action is owner-local IPC only, as the transport gate denies every automation action not on its TCP read list.

#### Rich definitions

An envelope `definition.create.v1` or `.revise.v1` carries a rich `AutomationDefinition`. The typed envelope validates it, including its JCS `integrity` digest, and a mismatched digest is a non-adopted `VALIDATION_FAILED`. It is then projected onto the executable `RoutineDefinition` that the scheduler and runner still run:

- `display.name` and `tags` map to name and tags;
- the schedule's `rrule` and `timezone` map across;
- `action.prompt` and `cwd` map across;
- `binding.familiarId` maps across;
- `runtimeRequirements.runtimeId` and `model` map across, with `coven-code` as the default runtime;
- `policies.timeout.perRunMinutes` and `policies.retry` map across;
- misfire is `latest` and overlap is `forbid`.

The projection runs through the same create and revise transactions, validation, capability negotiation, adoption and events as a routine body. The rich body is stored verbatim (canonical JCS) beside the routine. `definition.get.v1` returns it as `definition`, regenerated for the row's current `revision` and `lifecycleState` with its integrity recomputed, so it stays accurate after activate, pause or disable.

**Published digest.** A richly authored revision is identified everywhere by its document's `integrity`, the value create and revise return. Lifecycle events, occurrence and run reads, and the Runtime Authority execution binding, and therefore receipts, all publish it. Scheduling and dispatch still fence on the digest of the executable routine JSON, stored as `definition_digest` and recomputed by the scheduler and runner. A revision with no rich document publishes that routine digest instead: a legacy definition, a routine-bodied revision, or a revision committed by a binary without rich bodies. Migrated history with no stored digest is not attributable to a revision, so it still publishes none. Events are immutable, so a v0.4.7 event keeps the routine digest it was written with. A stored receipt may name either digest of its revision, because a binding persisted before this change pinned the routine digest.

The rules:

- **Create** must be `revision: 1` in `lifecycleState: "draft"`: new definitions start in draft and run nothing until activated.
- **Revise** must be `revision: expectedRevision + 1`, and write `paused` for a draft, invalid or paused definition and `active` for an active one, because activation and pausing are their own commands. Anything else is `ILLEGAL_TRANSITION`.
- **Refused as `CAPABILITY_UNSUPPORTED`, rather than dropped:** `policies.delivery` (atomic output targets are refused by the capability profile) and `activation` windows.
- **`binding.authority`** is required by the schema. It is stored as a reference and not enforced until trusted Runtime Authority exists (#857).
- **Replacement.** A routine-bodied revise replaces the rich body, and a rich request and a routine request can never share an adoption key.

**Idempotency storage note for implementers:** the adoption key must be persisted in the same transaction as the state change it drives (a `command_adoption` table keyed by adoption key storing the first terminal outcome, including durable domain rejections), so replays and changed-request conflicts are answerable without recomputation. A rejected key is retained: the exact rejected request returns the stored rejection, while a corrected or otherwise changed request must use a new key or receive `ADOPTION_REPLAY_MISMATCH`.

The Rust authority implements this rule in `automations/command_adoption.rs`. Versioned create and revise commands always derive their new RFC 8785 request digest from one lossless tagged `kind: wire` representation of the submitted definition, independent of parser acceptance and the current capability profile; the digest also covers the versioned command name and `expectedRevision` where applicable. Replay matching additionally recognizes the already-shipped normalized `kind: valid` digest only when the submitted definition is structurally identical to the current parsed-and-serialized `RoutineDefinition` value (ignoring object-key order), plus the lossless `kind: invalid` and `kind: unsupported` digests for an exact wire body. This preserves prior adoptions without allowing serde defaults or omitted fields to make a changed request alias an older normalized digest, while ensuring new adoptions never change fingerprint form when parsing or capability support evolves. Malformed versioned command fields likewise use a lossless tagged JSON fingerprint, so unsafe integers, missing fields, and other non-contract values receive deterministic durable rejections instead of reusable-key failures. Only a missing or structurally invalid `adoptionKey` is rejected before adoption. The versioned control-action ids `coven.automations.definition.create.v1`, `.revise.v1`, and `.tombstone.v1` require `adoptionKey`; revise/tombstone also require `expectedRevision`. Their `.get.v1` response includes `revision` and `tombstonedAt`; `.list.v1` includes `revisionById`, and `includeTombstoned: true` exposes retained tombstones through `tombstonedAtById`. Definitions persist an internal authority version: migrated and legacy-created rows begin in legacy mode, while v1 create/revise/tombstone marks a row as v1-managed. The unversioned `coven.automations.create/update/delete/list/get` actions retain their prior permissive request parsing and wire-visible missing-delete and erase/recreate behavior for legacy-mode rows, but cannot overwrite or erase a v1-managed row. Internally, legacy delete/recreate tombstones and revives the retained row with a monotonically increasing revision, preventing stale v1 CAS requests from matching a recreated identity. Legacy mutations still execute inside the append-only transactional adoption boundary. Exact versioned replays return the stored result and original `eventRef` without a second mutation or event, except that old v1 create/revise `VALIDATION_FAILED` responses are durably scrubbed to the static envelope before replay. Changed requests under a retained key return `ADOPTION_REPLAY_MISMATCH`, stale revisions return `REVISION_CONFLICT`, and versioned tombstone requests create a new tombstone revision rather than erasing the authority row. A legacy delete that reports `deleted: false` is a committed compatibility response, not a state mutation, and therefore never fabricates a lifecycle event. `coven.automations.definition.activate.v1` and `.pause.v1` take `id`, `adoptionKey`, `expectedRevision` and an optional `reason` (at most 500 bytes), like `.disable.v1`. Activate moves a `paused` definition to `active` and pause moves an `active` one to `paused`, each as a new revision that changes only the stored status and appends one `definition.activated` or `definition.paused` event in the same transaction. Activation re-validates the stored body as a revise to `ACTIVE` would. Every other starting state is `ILLEGAL_TRANSITION`: a disabled definition never reactivates directly, and draft and invalid definitions need a revise. Both wake the scheduler. Neither checks caller authority, which remains #857's work, as for every definition mutation. `coven.automations.definition.health.v1` takes `id` and returns the same `{ health }` projection as the unversioned `coven.automations.health`, but a missing definition is typed `NOT_FOUND`, a tombstoned one `GONE_TOMBSTONED`, and a store failure `INTERNAL`, where the unversioned action returns an untyped rejection. `coven.automations.run.history.v1` pages one automation's runs, optionally for one `occurrenceId`, newest first by start instant then `id`, from one SQLite snapshot that also covers each run's attempts and cancellation. It takes `automationId`, an optional `limit` (1–100, default 20) and an optional opaque `cursor` of at most 256 characters, and returns `{ automationId, occurrenceId?, runs, cursor: { current?, next?, hasMore } }` with the same run projection as `coven.automations.runs`. Like occurrence history, the cursor is a canonical unpadded base64url keyset position, and start times written at millisecond and nanosecond precision are ordered by instant. Malformed requests are typed `VALIDATION_FAILED`. `coven.automations.legacy.import.v1` takes `adoptionKey`, `source` (only `codex-automation-toml`) and an optional `dryRun`. It imports the same Codex definitions as the unversioned `coven.automations.import`, but lands each one in `draft` as a v1-managed row with one `definition.imported` event, inside the adoption transaction with a savepoint per definition. Each imported row's `createdAt` and `updatedAt`, and its event's `recordedAt` and `observedAt`, carry the adoption's `adoptedAt`, kept monotonic against any earlier event on that id, rather than the wall clock. The unversioned action still creates `paused` rows. An id already in the store, tombstoned or not, is skipped and reported as `<id>: already exists`; a later source file that repeats an id this run has already taken is skipped and reported as `<id>: duplicate source id`. `dryRun: true` reports the same outcome and writes nothing. A replay returns the stored report without re-reading the filesystem. A draft cannot be activated; a revise that validates it moves it to `paused`, and a revise of a `draft` or `invalid` definition to any other status is `ILLEGAL_TRANSITION`.

## Errors and status mapping

Specified by `error-envelope.schema.json`. Domain failures are errors; a rejected or failed domain operation MUST NOT be wrapped as `accepted: true` merely because routing succeeded. This is the direct fix for the current `automation_event` behavior (`control_plane.rs`) that emits `ok/accepted/completed` around `{"error": ...}` payloads.

Twenty typed codes with a frozen HTTP mapping (also machine-readable in the schema): validation and schema-version refusals → 400; not found → 404; tombstoned → 410; adoption/revision conflicts, cancel-pending, overlap, out-of-order stream → 409; capability, transition, retry-disposition, ambiguous-retry refusals → 422; authority/approval → 403; payload too large → 413; concurrency → 429; deadline → 504; internal → 500.

Control-action transport mapping: `POST /api/v1/actions` (`crates/coven-cli/src/api.rs`, `route_action`) keeps its `ControlActionResponse` shape but the automations actions MUST surface domain failures as `ok: false, accepted: false, status: rejected` with the typed error envelope embedded, and the transport status MUST be the mapped one — exactly what `rejected_action` already does for routing failures. The same command handlers back both transports and return the same typed outcomes; the router stops assembling domain payloads (its current payload builders move into the shared handlers).

## Event/changefeed

Specified by `event-envelope.schema.json`.

- **Envelope:** `schemaVersion`, `eventId` (globally unique), `stream {kind, id}`, gapless `sequence` per stream, `recordedAt`/`observedAt`, `producer`, optional `causation` (adoption key, cause event id, correlation id), object ids as applicable, `kind`, user-safe `summary` (no secrets, no prompts), typed `payload`, `privacy`, optional `integrity`. The event kind discriminates the payload: definition lifecycle kinds use definition payloads, each transition kind requires its matching entity, and misfire, receipt, and snapshot kinds use only their corresponding payload.
- **Streams:** `automation/{id}`, `occurrence/{id}`, `run/{id}`, plus a global `feed`. Stream-local sequences are gapless and append via compare-and-set; out-of-order appends are refused (`STREAM_OUT_OF_ORDER`), never reordered.
- **Delivery:** at-least-once. Consumers deduplicate on `eventId` and refuse regressions against their cursor (the golden vectors pin both).
- **Read:** `events.read.v1` with `after` (exclusive sequence) or `from` (timestamp, resolved to a concrete cursor in the response); `events.subscribe.v1` with an opaque `checkpoint`. Expired checkpoints return `CURSOR_EXPIRED` (410) with the expiry instant — never a silent rewind.
- **Rehydration:** the read model is a fold: dedupe by eventId → apply strictly-increasing sequences → final state. Reconnection and duplicates converge to the same state (vector `event-replay-rehydrates-deterministically`). Occurrence records carry `eventWindow` so a reader knows the stream bounds it read.
- **Compaction:** `feed.snapshot` events carry `throughSequence` plus compacted state; consumers fold the snapshot and apply strictly-later events. Retention may compact streams only behind a snapshot.

The Rust authority persists this contract in `automations/contract/events.rs`. Each stream has a durable next-sequence row, and append advances that head with compare-and-set inside the same SQLite transaction as the domain mutation and adoption record. A duplicate event id or unexpected sequence leaves both the event row and stream head unchanged. Definition create, revise, and tombstone commits append schema-validated lifecycle events; rejected commands and compatibility no-ops append nothing. Store upgrade adds one deterministic `definition.imported` baseline per retained definition so event consumers do not begin from an empty stream; its `recordedAt` is the migration time while `observedAt` retains the legacy row's update time. Codex TOML imports append the same typed imported lifecycle event in the transaction that inserts the definition.

Occurrence, run and attempt transitions are published by SQLite triggers in `automations/transition_events.rs`, so every state write commits or rolls back together with its event, at every write site, including multi-row batch updates.

- **What is published.** Creating a row publishes `from: "none"`. Every change of an occurrence's `state`, a run's `status` or an attempt's `state` publishes `from`/`to`. A write that leaves the state unchanged publishes nothing.
- **Streams.** Occurrence events go to `occurrence/{id}`. Run and attempt events go to `run/{id}`, the stream receipts already use.
- **Bookkeeping.** The trigger keeps the same stream-head bookkeeping as `append_event`, so Rust appends on the same stream (receipt events) continue the gapless sequence; the no-launch receipt therefore takes its sequence after its settlement transitions.
- **Event content.** Each event id is one random 128-bit value, like Rust-built ids, so ids are unique across stores and match the stored column. The `reason` is the occurrence failure reason or the attempt state reason (or failure class) when present, otherwise a generic statement.
- **Identifiers.** Optional id fields are included only when they match the contract identifier shape, so a legacy row cannot make its stream unreadable.
- **No backfill.** History before the triggers existed is not backfilled, so a stream may begin mid-lifecycle, and consumers treat its first prior state as unknown.
- **Older binaries.** The triggers live in the store, so a rolled-back binary that predates them still publishes its transitions. Its own definition events interleave on the same feed, and the feed and stream heads stay gapless (see [Migration](#migration-from-816)).

The control actions `coven.automations.events.read.v1` and `coven.automations.events.subscribe.v1` expose bounded pages. Reads accept either an exclusive `after` cursor or a valid UTC `from` timestamp and return the resolved concrete cursor; timestamp resolution compares normalized epoch milliseconds rather than RFC 3339 text. The `feed/all` stream pages all domain events in commit order using its own cursor while retaining each event's original domain stream envelope. Subscribe accepts either `after` or an opaque checkpoint; checkpoints are bound to one stream, expire after 24 hours, and return typed `CURSOR_EXPIRED` responses rather than rewinding. Expired checkpoint records remain available for a seven-day diagnostic grace period and are then pruned in bounded batches during later reads. Reducer conformance tests prove duplicate delivery, reconnect, sequence-regression refusal, and snapshot-plus-strictly-later-tail convergence.

## Scheduler clock and wake boundary

The daemon scheduler owns one injected clock/wake boundary in `automations/daemon_tick.rs`. Production wall time and monotonic time come from `SystemAutomationClock`; deterministic tests supply scripted time and wake outcomes without sleeping. Each pass reads authoritative UTC through that boundary for reconciliation, planning, claiming, and every dispatch lease check instead of mixing an injected scheduler time with direct wall-clock reads. The periodic deadline is monotonic, so wall-clock changes cannot lengthen or shorten the current wait by accident; the next pass re-reads authoritative wall time and replans from durable occurrence fences.

Scheduler authority is local-first and single-writer. Before startup recovery or any scheduler pass, the process acquires the profile-local `automations-scheduler.lock` advisory lock and advances the singleton `automation_scheduler_authority` generation in SQLite. Scheduled claims pin that generation in `automation_occurrences.scheduler_generation`; planning, durable dispatch, runtime ownership publication, and rejected-launch settlement fail closed when the pinned owner/generation is no longer current. The `coven.automations.tick` control action may plan durable occurrence fences and wake the registered scheduler, but it never claims work without that authority. A clean shutdown clears only its exact owner/generation, while a crash relies on operating-system lock release and the next owner advances the durable generation before reclaiming unlaunched work. This composes with `daemon-serve.lock`: the daemon lock excludes duplicate serving processes, while the scheduler lock and SQLite generation protect directly started schedulers and reject stale persisted work after restart. This is supported only when the lock file and SQLite database share one local host filesystem. Network filesystems and multi-host leader consensus are explicitly outside the v1 authority model.

The read-only `coven.automations.scheduler.status.v1` control action exposes the durable scheduler owner/generation and acquisition time, details for the last completed startup, deadline, or wake pass, and bounded queue counts. `authorityAssigned` means the SQLite authority row still names an owner; it is deliberately not a liveness claim because a crashed process releases the OS lock without rewriting SQLite. Last-pass publication records scheduled, started, and finished timestamps, monotonic duration, start lag in milliseconds, pass outcome/error class, and planning, recovery, claim, dispatch, and failure counts. A failed pass preserves counts from every completed phase and reports later-phase counts as `null` rather than inventing zero progress. Publication uses the same exact owner/generation fence in an immediate transaction, so a stale scheduler cannot overwrite its successor's diagnostics. The status response is read from one SQLite snapshot. `oldestEligibleAt` follows scheduler claim semantics: it selects the latest due fence per routine, admits only definitions that pass the scheduler's full durable validation unless a persisted retry is ready, and excludes quarantined or overlap-blocked work. `oldestEligibleAgeMs` reports its nonnegative queue age at snapshot time, `batchLimit` publishes the scheduler's fixed admission budget, and `planningBatchLimit` plus `planningAfterDefinitionId` expose the bounded planning page and its durable progress cursor.

Each scheduler pass evaluates at most 64 non-tombstoned raw definition rows, claims at most 64 eligible occurrences in oldest-scheduled order, supersedes at most 64 stale misfires, and dispatches at most 64 existing claims in the same order. Definition planning uses a durable circular `(name, definition id)` keyset cursor. Paused, invalid, and quarantined rows consume the planning budget and advance the cursor, so a malformed or inactive prefix cannot starve later definitions. Occurrence fences commit independently before the cursor advances: a crash during cursor persistence repeats the same page after restart, and the unique occurrence fence makes that replay idempotent. A missing cursor row is recreated. Cursor writes compare a monotonic revision as well as the composite key, so overlapping scheduler and planning-only control passes cannot regress progress after a circular ABA; scheduler-owned advancement also verifies the exact owner/generation fence. Normal scheduled claims are admitted only for definitions successfully evaluated on the current page, while ready persisted retries remain independently eligible. A routine with more than 64 stale fences is drained across passes and its latest fence is not claimed until older rows are durably superseded. SQL applies claim and dispatch limits before occurrence materialization, so a large due or recovered backlog does not create an unbounded in-memory dispatch list. Remaining definitions, planned occurrences, and claims stay durable for later wake/deadline passes; the per-routine overlap fence remains stricter than the global batch budget.

This planning bound does not yet make every scheduler definition read bounded. Eligibility and scheduler-status computation still validate the full active definition catalog before selecting a bounded occurrence page. That separate catalog-scan limit remains required before the scheduler can claim a fully bounded end-to-end definition workload.

The owner-local `coven.automations.occurrence.leases.v1` diagnostic reads every occurrence carrying a non-null lease owner or expiry, including expired leases and terminal remnants. It accepts an optional exact `automationId`, `limit` (1–100, default 20), and opaque `cursor`. Filtering precedes the limit. Partial indexes support ascending occurrence-ID keyset traversal without sorting all occurrence history. Cursors are canonical and bound to the selected automation filter; changing that filter requires starting a new traversal.

The successful response uses `result` with schema version `coven.automations.leases.v1` and no lifecycle `event`. It contains server `observedAt`, `leases`, and `cursor: { current, next, hasMore }`. Each lease reports occurrence/automation IDs, recognized state, owner presence and a SHA-256 owner reference, normalized expiry with `active`, `expired`, `missing`, or `invalid` classification, scheduler generation, occurrence fence generation, and bounded metadata issue codes. Invalid owner, state, and expiry text is omitted. Invalid identifiers refuse the page with a static error. Raw owners, reasons, paths, prompts, and logs are excluded. An unexpired persisted lease does not prove that its owner process is alive.

Use `coven automations leases` to inspect this metadata through identity-bound daemon IPC:

```sh
coven automations leases --automation-id nightly-check --limit 100 --json
```

Pass the returned `cursor.next` with `--cursor` and the same automation filter to continue. Omit `--automation-id` for all lease-bearing occurrences. Text output adds a description before the same minimized JSON. The CLI never opens SQLite or starts the daemon. Missing or stale discovery, refused requests, and malformed responses produce bounded errors without printing daemon error text. Start or repair the daemon separately with the normal daemon commands.

Each page observes one read transaction. Separate pages observe current state, so leases created, cleared, or changed between requests can change the remaining results. The read does not renew leases, recover occurrences, wake the scheduler, or dispatch work. TCP requests are refused before store access. This diagnostic does not complete the doctor, explanation, event, schedule, reconciliation, safe-operation, or incident-runbook requirements tracked in #858.

The read-only `coven.automations.occurrence.list.v1` action exposes bounded operator views over due, eligible, claimed, running, and recovery-required occurrences. `due` includes every planned row whose scheduled time has arrived, while `eligible` reuses the scheduler's exact validated-definition, latest-only, retry-readiness, quarantine, timeout, and overlap rules; the distinction makes blocked backlog visible without presenting it as claimable work. Claimed, running, and recovery-required rows include the exact lease owner/expiry, scheduler generation, occurrence fence generation, and failure reason. `coven.automations.occurrence.get.v1` reads one occurrence and its bounded correlated run and attempt records from one SQLite snapshot, including immutable revision/digest pins, authority profile and receipt references, timeout, adoption key, occurrence fence generation, and dispatch generation. The detail response returns at most 20 runs and sets `runsTruncated` when anomalous duplicate history exceeds that bound; the schema limits each run to ten attempts. An optional `automationId` restricts any list view to one automation. The restriction is part of each view's query, so the limit bounds that automation's rows rather than a global page filtered afterwards; `eligible` applies it inside the scheduler's own eligibility query, which the scheduler itself calls unrestricted. An empty or non-string `automationId` is rejected. `coven.automations.run.get.v1` reads one run by `id`, with its attempts, from one SQLite snapshot and returns the same run projection as `occurrence.get.v1`, or `{ "run": null }` when no such run exists. `coven.automations.occurrence.history.v1` pages one automation's occurrences in every state, terminal ones included, newest first by instant then `id`, from one SQLite snapshot. Millisecond scheduled rows and nanosecond manual rows are ordered by their instant, not their text. It takes `automationId`, an optional `limit` (1–100, default 20) and an optional opaque `cursor`, and returns `{ automationId, occurrences, cursor: { current?, next?, hasMore } }`, where `current` echoes the cursor that was requested. The cursor is an unpadded base64url keyset position; each page starts strictly after the previous page's last row, so rows planned while a caller pages never shift a later page. Only a canonical cursor this producer could have issued is accepted. History reflects what the definition's `occurrenceHistory` retention class has kept. All four actions are diagnostic only: they neither renew leases nor mutate lifecycle rows, and each page is capped at 100 records.

Startup first recovers daemon-owned launches only when a durable containment receipt proves that runtime admission closed before any process was spawned, then restores every remaining daemon claim without a run to `planned`. A persisted `created` session without that no-process proof is ambiguous and is never replayed automatically because a harness may have received its prompt in argv before ownership publication. Safe restorations preserve the claim attempt counter so the next accepted claim receives a strictly newer fence generation. Before spawning the worker, the daemon captures a UTC startup cutoff. The immediate startup reconciliation may treat a missing receipt as previous-daemon containment only for a daemon-owned scheduled launch or a run-now launch created before that cutoff; launches created concurrently by the newly serving daemon still require durable containment evidence (#1502). The same reconciliation fails a run-now claim from before the cutoff that has no run, `daemon restarted before launch`: its launch writes the run before anything starts, so it launched nothing, and the owner's replay sees a terminal occurrence rather than a claim held until its lease expires. Mission occurrences are excluded. The daemon then launches the scheduler worker before it begins serving requests, and that worker immediately runs the complete ordered reconciliation and due-work pass. Runtime dispatch cannot delay the daemon's bounded readiness handshake, while the pass still begins before transport admission. Successful definition create, revise, or tombstone actions notify only the scheduler registered for that Coven home, interrupting the periodic wait so newly active or changed definitions are replanned promptly. Shutdown sets the same wake signal before runtime admission closes and gives the scheduler a bounded join window; a worker still inside another bounded operation is detached only for the immediately following process exit. A typed pre-spawn admission rejection writes the no-process receipt before removing its provisional run and session and restoring the occurrence to `planned`; any other unlaunched daemon claims are likewise restored rather than expiring terminally. If process exit wins before that transaction commits, the receipt authorizes the same recovery before the next daemon accepts requests. Wake generations are observed across each pass, so a mutation racing with reconciliation is not lost; multiple pending notifications may coalesce because durable definitions and occurrence fences remain the authority.

## Crash and restart certification

Deterministic failure injection certifies the currently implemented durability boundaries. SQLite abort triggers interrupt mutations between statements and the owning transaction must roll back. The planning, claim, launch, and settlement tests additionally close and reopen the durable store; planning and settlement then repeat the interrupted pass to prove convergence from the last committed evidence without duplicate dispatch or false success.

| Boundary | Certification |
| --- | --- |
| Definition revision commit | Definition/adoption/event rollback is covered by `event_append_failure_rolls_back_definition_and_adoption`; timezone migration also rolls back its full batch when event append fails. |
| Occurrence planning | `planning_failure_restarts_without_duplicate_or_missed_fences` proves a partially completed pass resumes idempotently with one fence per routine. |
| Claim commit | `claim_failure_rolls_back_superseded_misfire_rows` proves superseding old misfires and claiming the latest row are one atomic mutation. |
| Command adoption | Definition command replay, revision conflict, and event-append rollback tests prove one adopted outcome with no fabricated event. |
| Runtime dispatch request and session creation | `durable_launch_failure_rolls_back_session_run_and_attempt` proves failed attempt persistence leaves no orphan session, run, or attempt and terminalizes the manual occurrence with the exact refusal. |
| First runtime ownership publication | Retained/publication-error and terminal-before-publication tests preserve nonterminal ambiguity or reconcile durable terminal session evidence without replay. |
| Runtime terminal observation and run settlement | `terminal_settlement_failure_rolls_back_and_retries_from_session_evidence` proves occurrence, attempt, and run settlement is atomic and repeatable from the unchanged terminal session record. |
| Main-session result delivery | The flat `outputTarget: {"kind": "main-session"}` is the first target certified against the atomic delivery bar in `definition.rs` (`DeliveryCriterion`, #1179). `every_terminal_path_records_the_obligation_with_the_run_status` and `a_rolled_back_settlement_leaves_no_obligation` prove the obligation commits with the terminal status; `a_failed_discharge_rolls_back_the_notice_with_the_record` and `a_replayed_delivery_converges_on_one_notice` prove the notice and its `delivered` record commit together exactly once. |
| Delivery temp write and rename/commit | Not executable in v1: file-path targets, flat or `policies.delivery`, remain refused until a file target clears the same bar. No release may claim these boundaries while that capability remains refused. |
| Receipt commit | The receipt component proves atomic immutable commit, replay convergence, exact terminal correlation, and rollback on event failure. Production terminal receipt wiring remains tracked by #857 and is not implied by component tests. |
| Event/changefeed publication | Gapless sequence, duplicate-id refusal, definition mutation rollback, and receipt rollback tests prove event publication cannot commit apart from its owning domain mutation. |

## Capability negotiation

`capabilities.json` lists the complete supported, experimental, and refused
base-v1 variant profile. The daemon deserializes those packaged bytes into a
strong Rust projection and publishes that exact object as
`coven.automations.variantNegotiation` in `GET /api/v1/capabilities`; unrelated
catalog entries omit the optional field. The delivery shape remains reserved
in the schema and type projection, but schema validity does not override
capability refusal. Rules:

- A definition referencing a variant absent from the producer's supported list MUST be refused with `CAPABILITY_UNSUPPORTED`, naming the variant. Nothing is guessed, defaulted, or silently downgraded — the same fail-closed stance as the #816 RRULE vocabulary gate (`rrule.rs` refuses unsupported frequencies instead of approximating).
- Refusal is per-variant and additive: refusing one variant says nothing about others.
- The current control route accepts the flat #816 `RoutineDefinition` JSON. Its
  negative-negotiation projection maps flat `outputTarget`, `misfire`,
  `overlap`, retry `backoffPolicy`/`retryableClasses`, exact timezones, and
  unsupported RRULE frequencies to stable variant identifiers. Exact
  trigger/action/condition and policy support is read from the packaged
  capability profile; RRULE grammar and retryable failure-class vocabulary
  remain owned by the Rust schema types. It also recognizes richer nested
  `trigger`, `conditions`, `action`, retention, and other policy hints only to
  classify a refusal when the surrounding flat compatibility definition is
  otherwise valid.
- A rich hint is removable only when every supplied subsection satisfies its
  v1 structural requirements. The schedule and familiar-invocation unions
  require `version: 1` plus their required fields; schedule RRULEs are parsed
  after neutralizing only an unsupported `FREQ`, timezone syntax is validated
  without resolving host `local`, retry conditionals are enforced, delivery,
  misfire, and concurrency reuse the Rust contract types, and unsupported
  unions require an exact identifier discriminator plus `version: 1`. Unknown
  members on an unsupported union remain opaque. A nested shape composed solely
  of supported hints still proceeds to ordinary flat definition validation and
  is not accepted as the normative rich object.
- Malformed types, missing required fields, and malformed syntax within a
  supported RRULE frequency remain `VALIDATION_FAILED`. Policy lookup uses
  exact wire values without trimming or case normalization. Unsupported
  identifiers are bounded to identifier-like ASCII components before they are
  returned, and response messages never echo nested request values.
- Only adopted `definition.create.v1` and `definition.revise.v1` use this
  preflight. Their rejections are stored in the existing adoption ledger, so
  exact retries replay the same rejection and changed requests return
  `ADOPTION_REPLAY_MISMATCH`; rejected commands mutate no definition, revision,
  occurrence, run, or event. New adoption canonicalization always uses the
  lossless `kind: wire` definition fingerprint without consulting parser or
  capability status. Exact retries also recognize all prior definition digest
  forms: normalized `kind: valid` only when parsing and serialization preserve
  the submitted JSON structure, and lossless `kind: invalid` or
  `kind: unsupported` for an exact wire body. Create/revise resolve `local`
  only immediately before persistence. Parser and persistence validation
  failures become durable `VALIDATION_FAILED` outcomes with the static message
  `automation definition failed validation`. Exact replay also replaces any
  older v1 create/revise validation envelope with that static response in the
  adoption transaction, retaining only `currentRevision` when present, so
  immediate, replayed, and stored adoption responses do not echo submitted
  values. Legacy create/update/import behavior is unchanged.
- Unknown values inside a supported variant are still unknown variants.
- The negative path is also a schema property: v1 unions are closed, so an unknown variant fails schema validation before negotiation is even needed; producers that relax schema validation in future profiles still refuse at the capability layer.

This slice does not implement the rich `AutomationDefinition` persistence
boundary, the remaining normative commands, broader changefeed work, or
cross-repository canaries required to complete #855.

## Canonicalization and digests

Digests (definition integrity, receipts, event integrity where required) are SHA-256 over RFC 8785 (JCS) canonical JSON: UTF-8, recursively key-sorted, no whitespace, minimal escaping, ES6 number formatting. The golden vectors pin actual digest values computed this way over integer/ASCII-only fixtures, so any conformant JCS implementation reproduces them byte-for-byte. Producers MUST NOT digest ad-hoc serializations.

## Migration from #816

Non-destructive, no data loss, no rewritten history:

1. **Definitions:** on first contract adoption, each stored `automation_definitions` row gains sidecar columns (`revision` = 1, `integrity` = SHA-256 over the RFC 8785 canonical form of its existing `definition_json`, lifecycle mapping `ACTIVE → active`, `PAUSED → paused`, default `draft` for import). The stored `definition_json` text stays byte-identical: migration parses it only to compute the portable JCS digest and never rewrites it. Malformed retained JSON also stays byte-identical, is marked `invalid`, and is counted as unverifiable instead of blocking store startup.
2. **Occurrences:** every existing row that can be correlated to a retained definition revision pins that exact `automationRevision` plus the definition digest. The correlation is accepted only when the retained definition's last update is no later than the occurrence, so a revision made after the occurrence is never retroactively attached. The `attempt` counter maps to fence `generation` (claim already increments it in `claim_due_occurrence`); state strings map 1:1 (`planned/claimed/running/succeeded/failed`) with `succeeded/failed` becoming the v1 terminals of the same names and implementation-only `skipped` migrating to v1 `superseded`. History older than the retained definition row (including a hard-delete followed by reuse of the same ID) remains explicitly unverifiable rather than being falsely attributed to the replacement definition.
3. **Runs:** `automation_runs` rows inherit the exact pin from their retained occurrence and map v1 `state` from `status`; the ledger's `exit_code/log_json/output_commit` columns carry into `terminalDisposition`/`delivery` without backfilling receipts — receipts exist only for runs that produce them after adoption (receipts are never fabricated for history). A run whose occurrence reference was removed by the legacy `ON DELETE SET NULL` behavior remains unverifiable rather than borrowing the current definition's digest.
4. **Wire compatibility:** the legacy control actions (`coven.automations.*`, `control_plane.rs`) continue to respond during migration, each response additionally carrying the contract profile; new commands are additive. The unversioned `coven.automations.import` and the versioned `coven.automations.legacy.import.v1` (`source: codex-automation-toml`) are two separate implementations in `import_legacy.rs`, not aliases. They share only the non-destructive read-and-plan step (`plan_codex_import`: source files are never modified, unsupported schedules are reported and skipped) and both append one `definition.imported` event with `payload.importedFrom: codex-automation-toml` per imported row. Everything after planning differs:

   | | `coven.automations.import` (`import_legacy_codex_automations`) | `coven.automations.legacy.import.v1` (`import_codex_as_draft`) |
   | --- | --- | --- |
   | Lifecycle of imported rows | `PAUSED` / `paused`, legacy-mode (`authority_version = 0`) | `draft`, v1-managed (`authority_version = 1`) |
   | Adoption key and replay | none; every call re-reads the filesystem and re-attempts the inserts | `adoptionKey` required; a replay returns the stored report without re-reading the filesystem |
   | `dryRun` | not supported; the request payload is not read | supported; creates no definition rows or `definition.imported` events; the adoption report is persisted for replay |
   | Transaction boundary | one `IMMEDIATE` transaction per definition, committed independently | inside the adoption transaction, with a savepoint per definition |
   | Id already in the store (tombstoned or not) | the `INSERT` fails and the id is reported under `failures` | skipped and reported under `skipped` as `<id>: already exists` |
   | Later source file repeating an id this run has taken | the second `INSERT` fails and is reported under `failures` | skipped as `<id>: duplicate source id` |
   | Row and event timestamps | wall clock at insert time | the adoption's `adoptedAt`, kept monotonic against any earlier event on that id |

   Neither path populates `provenance.importedFrom` on the stored definition; see the `provenance` note under `AutomationDefinition` above.
5. **Nothing is deleted:** no definitions, occurrences, or run history are erased at any step (acceptance criterion), and the migration is idempotent. `automation_contract_migrations` records migrated and unverifiable row counts; a second initialization performs no automation-row writes.

The Rust implementation lives in `automations/contract/migration.rs` and runs inside the store initialization transaction. New definition mutations maintain the JCS digest and lifecycle sidecars, new occurrences copy the current revision/digest atomically, and runs inherit the occurrence pin. Dispatch refuses an occurrence if its pinned revision/digest no longer matches the current definition; executing a later definition body under an older historical pin is never allowed.

**Evidence from released stores.** `automations/release_upgrade_tests.rs` upgrades stores that the v0.4.3 (pre-contract) and v0.4.6 daemons wrote through their own control actions. The fixtures are in `crates/coven-cli/tests/fixtures/automations-release-stores/` and are regenerated by `scripts/generate-automation-release-stores.sh`. Each upgrade keeps every status, keeps imports paused, and keeps each body's bytes and digest. History whose definition was edited after it ran stays unverifiable. Each definition gains exactly one baseline, no transition history is backfilled, and a second start changes nothing.

**Rollback.** Rolling back to v0.4.6 is supported, and the triggers stay in place. The v0.4.6 daemon starts on an upgraded store, and its writes still publish transitions on a gapless feed. It cannot change a v1-managed row through the unversioned actions. Its versioned revise, however, does not know rich bodies and leaves the old one behind. On its next start, this producer drops any rich body whose current revision has no recorded rich revision, rather than serving the old body as the new revision. Recorded revisions stay. The rollback fixture is the v0.4.6 store after this producer upgraded it, a rich draft was created, and v0.4.6 ran it again.

## Implementation boundaries

- `crates/coven-cli/src/automations/**` may implement the contract but is not its specification; this directory plus `spec/coven-automations/v1/` is the specification.
- Control actions and any HTTP routes delegate to the same command handlers and return the same typed outcomes; the router stops being a payload assembler.
- Cave, SDK, and Psyche consume the pinned artifacts (`schemas`, `test-vectors.json`, `coven.automations.v1.d.ts`) as packed/released artifacts — never source-relative imports, never hand-maintained parallel types.
- This protocol does not move schedule authority into Psyche or authority semantics into Cave: it binds references (`principalId`, `approvalPolicyRef`, `familiarId`) and defers semantics to their canonical layers.

## Corresponding Rust types

The Rust projection lives under `crates/coven-cli/src/automations/contract/` with serde types renamed to camelCase (`#[serde(rename_all = "camelCase")]`, the existing wire style in `definition.rs`). Each struct maps 1:1 to a schema (`AutomationDefinition`, `AutomationOccurrence`, `AutomationRun`, `AutomationAttempt`, `AutomationReceipt`, `CommandEnvelope`, `CommandResponse`, `ErrorEnvelope`, `EventEnvelope`), uses `#[serde(deny_unknown_fields)]` on closed v1 objects to mirror `additionalProperties: false`, and uses `serde_json::Value` only for the explicitly open extension/state objects. Status enums map to the schemas' enums exactly; the schema files remain the source of truth.

## Verification matrix

| Issue requirement | Contract artifact | Required test suite |
| --- | --- | --- |
| Schema validation + Rust round-trip | all schemas | `schema-validation`, `rust-round-trip` |
| State-machine invariant preservation | `state-machines.json` | `state-machine-property-tests` |
| Adoption replay/conflict | command envelope semantics | `request-adoption-replay-and-conflict` |
| Expected-revision conflict | command envelope | `expected-revision-conflict` |
| Duplicate/out-of-order replay | event envelope + vectors | `duplicate-and-out-of-order-event-replay` |
| Typed transport/domain error mapping | error envelope + status mapping | `typed-transport-domain-error-mapping` |
| Golden vectors runnable outside the Coven crate | `test-vectors.json` (self-contained, digest recipe inline) | `golden-vectors-external-runners` |
| Packed/released artifact tests + cross-repo canaries | pinned `.d.ts` + schemas + vectors | `packed-artifact-canaries` (Coven, SDK, Cave pin exact artifacts) |
| #816 migration | migration section above | migration proof: pre/post digest equality, row counts, no deletes; `release_upgrade_tests` over release-written stores and a v0.4.6 rollback |

All suites are enumerated with `releaseState: proposed` in `conformance-manifest.json`.

## Alternatives considered (recommendations for the maintainer)

1. **Tolerant reader vs fail-closed unknown fields.** Chosen: fail-closed (`additionalProperties: false`) with an explicit namespaced extension bag, matching `spec/device-pairing/v1` ("unknown required restrictions fail closed") and the security-first posture of the repo. Alternative considered: ignore unknown fields for additive ease — rejected because silent reinterpretation is exactly the drift this issue exists to end; additive fields still land via a minor profile with dual-emit.
2. **`recovery_required` terminal vs non-terminal.** Chosen non-terminal with two explicit exits (`failed` or a new operator-approved attempt), because the issue requires retry/recover commands with explicit prior disposition while also requiring that ambiguous work is never auto-retried; a terminal `recovery_required` would make explicit recovery impossible without violating "retry creates a new attempt". Alternative considered: model recovery as a new occurrence — rejected because it forks the audit trail for one logical slot.
3. **Revision integer vs content-addressed definition ids.** Chosen monotonic integer + digest (the digest already gives content addressing); integer revisions give callers a trivial compare-and-set and match the store's row model. Alternative considered: content-hash identity — rejected as the primary key (history joins become opaque), kept as the integrity layer.
4. **RFC 8785 vs a Coven-private canonical form.** Chosen JCS: portable, implemented everywhere, and sufficient for v1's integer/ASCII digest fixtures. Alternative considered: a private canonicalization — rejected; it would force every canary to import Coven code, violating the independence requirement.
5. **Attempt-level retry within a run vs run-per-attempt.** Chosen retries-within-a-run (`attemptCount`, `priorDisposition`), matching the issue's wording ("current attempt", "retry creates a new attempt"). Alternative considered: a new run per retry — rejected; it would fragment authority bindings the run is supposed to pin.
6. **`cancelled` as request vs state.** Chosen: the request lives in `cancellation` metadata with `requestedAt`; `cancelled` is only committed on acknowledgment/reconciliation, keeping `CANCEL_PENDING` representable. Alternative considered: immediate cancelled state — rejected; it would let a client-authored transition lie about runtime state.

## Non-goals

- Implementing every future trigger or action variant (v1 ships `schedule` + `familiarInvocation` only).
- A general-purpose workflow language (no pipelines, no step graphs).
- Client-authored run state (clients issue commands; the authority commits transitions).
- Defining familiar identity or authority semantics independently of their canonical layers (this protocol binds references only).
