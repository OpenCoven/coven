---
summary: "Keep opened Threads veto windows tied to one typed terminal outcome."
read_when:
  - Changing Threads proposal decisions or startup recovery
title: "Threads terminal recovery"
description: "Typed close evidence, replay failures, and the boundary between rejection and quarantine."
source_adjacent_reason: "Documents the terminal audit guard and proposal recovery policy."
---

# Threads terminal recovery

An opened Threads veto window requires one typed terminal outcome, so you can
distinguish an applied change, a veto, and a failed revalidation in the audit.

```sh
cargo test --locked -p coven-cli --test threads_terminal_recovery
```

This target runs the actual daemon. Its historical-window fixtures seed audit
state only while the daemon is stopped. They exercise recovery, not a supported
scheduled-proposal publication route.

On Windows, the fixture owns a foreground `coven daemon serve` child and waits
for authenticated health under a bounded startup guard. It uses the real
`daemon stop` command and replaces the process before checking restart recovery.
This covers server authority and durable recovery, not the separate
[CLI lifecycle deadlines](../reference/threads-e2e.md#lifecycle-deadlines).
Dedicated lifecycle tests retain those contracts, including the two-second
standalone stop bound. Unix journeys continue to use the normal launcher.

## Terminal evidence

The central decision audit writer rejects duplicate terminal rows. It also
requires an opened-window row if and only if the decision carries typed
`window_close` evidence.

| Terminal event | Typed close reason |
| --- | --- |
| `proposal_approved` | `applied` |
| `proposal_vetoed` | `vetoed` |
| `proposal_rejected` | `evidence_diverged`, `revalidation_failed`, or `superseded` |

The `superseded` reason is part of the contract. The integrated decision layer
supports explicit supersession only after validating the replacement proposal.
See [Threads real-daemon E2E](../reference/threads-e2e.md) for supported scheduled
intake coverage; seeded historical recovery alone does not prove that path.

Deadline expiry starts revalidation. It does not authorize a write or replace
an opened window with `proposal_expired`. Human approval without a window
remains valid and does not fabricate close evidence.

## Recover without granting authority

Scheduled publication binds the exact pending-file bytes, including identity,
AUTO regression, and probe evidence, in a durable audit reservation before
exposing the file. After
an interruption, scheduler and decision entry can reconstruct a missing
submission receipt only from that binding. Changed bytes cannot acquire a new
receipt through recovery, and existing duplicate or inconsistent receipts still
fail the ordinary receipt gate. Recoverable publication failures retain and log
the binding for retry. The scheduler explicitly defers those proposal IDs and
paths, so their missing receipts do not trigger quarantine and unrelated due
work, terminal cleanup, and cursor progression continue. A direct decision for
the affected proposal reports the reconstruction failure instead of claiming it.
Global database failures still fail the pass rather than masquerading as partial
recovery.

Normal publication and receipt reconstruction share the same canonical detail:
the original `identity_evidence` and, for AUTO, `autoRegressionEvidence`. Recovery
copies these commitments from the bound body; it never recomputes original
authority from current configuration. An absent or null AUTO field is compatible
only for non-AUTO receipts, without bypassing historical identity-proof bounds.

Legacy-format intake also records a proposal-bound `proposal_submitted` row,
for both authority and coherence review. Before creating a decision request or
reservation, and again before execution, the daemon requires exactly one
matching legacy receipt. It checks the familiar, thread, targets, channel,
staging times, review lane, and the legacy tier/hash representation. A scheduled
receipt cannot authorize an envelope relabelled as legacy. The authority lane
remains unclassified at publication; its receipt never overrides protected
floors or grants approval.

Legacy receipts do not provide the scheduled protocol's exact-body recovery
binding. If legacy publication succeeds but its audit insert fails, the pending
file cannot be approved later or acquire an invented expiry terminal. The
daemon quarantines an unapplied orphan without first rewriting its request.
Existing applying state or any durable apply intent instead remains available
for explicit review, with its reservation and bytes preserved. Database errors
remain operational errors, not evidence for quarantine. Genuine matching legacy
receipts and their historical recovery continue through the existing decision
path; unknown review lanes retain the existing corrupt-envelope handling.

An unapplied proposal with an existing window fails closed when its familiar,
Ward configuration, or authoritative replay is confirmed absent or invalid.
Its rejection uses `revalidation_failed` and `replay_hash_matched = false`. If
live weave construction fails, recovery retains the committed window hash as
audit context. That hash is not evidence that current bytes matched.

An I/O failure reading the familiar registry or Ward configuration is not proof
of missing or invalid authority. Recovery retains the durable request, applying
state, and reservation for retry rather than closing or quarantining solely
because of that read failure. Byte reads are separate from UTF-8 decoding:
invalid UTF-8, like invalid TOML, is invalid authority content rather than a
transient I/O failure. This also applies when the legacy Ward backup is consulted.

Live promotion to a protected target still rejects before mutation. An
unavailable replay cannot turn that rejection into an indefinitely pending
window. Recovery preserves a previously recorded decision request rather than
switching verbs and conflicting with an interrupted approval.

Inconsistent human-labelled pending history with an existing window must be
rejected, never normalized into approval. Once a terminal row is durable,
repeated recovery consumes leftover pending state and reservations without
appending another terminal row or applying edits again.

For a current scheduled proposal relabelled as human-only, receipt divergence
can admit **rejection only** when the canonical original authority, complete
submission receipt, and exactly one matching opened-window record remain
provable. The reconstructed classification is never executed or persisted.
Decision-origin checks precede revision/replacement cleanup as well as
terminalization, even past retention. Invalid-origin claims are quarantined with
their bound reservations retained, not reset for a fresh automatic decision.
Any applying sidecar or durable apply intent excludes this proof, including
an intent whose sidecar was removed. Malformed or unbound receipts, openings,
or legacy lane sidecars remain corruption rather than a trusted close context.

A missing or changed private AUTO commitment can likewise justify rejection,
never approval, when the complete original receipt still passes fresh regression
replay and any window has exactly one fully matching opening. A no-window AUTO
refusal does not invent a typed close. This proof does not rewrite the executable
envelope or receipt, and excludes applying state and orphaned durable apply
intent. Malformed, duplicate, misbound, or unreplayable original evidence stays
outside this exception. Origin validation still precedes cleanup and rejection.
Once the AUTO commitments contradict, confirmed missing authority or failed
original replay is invalid submission evidence, not ordinary expiry eligibility.
Quarantine preserves the original request and reservation; retention must not
replace them with a new server expiry request. Genuine I/O errors remain
retriable, and an already-bound expiry transition retains its separate recovery
path.

A failed retained Ward-file guard can consult the final-authority callback to
preserve the typed refusal cause. This is error classification only: it remains
a proven no-write refusal even if the callback succeeds, never a retry that
bypasses the retained-file guard.

## Quarantine is not a close

An interrupted apply with unverifiable or inconsistent committed intent is
different from an unapplied proposal. Recovery quarantines that evidence rather
than asserting that no write occurred. Quarantine does **not** satisfy the typed
terminal invariant and requires separate resolution.

If the familiar or Ward authority disappears, becomes unreadable, or cannot be
constructed, an interrupted apply leaves the automatic retry queue. Its claim
bytes and recorded apply intent remain available for manual recovery. The
response reports `terminal = false` and `manualRecoveryRequired = true`; simply
restoring the configuration does not automatically resume a quarantined apply.

Do not delete quarantined intent or classify it as a completed rejection to
make the terminal count balance. This checkpoint also does not repair arbitrary
historical database corruption or infer missing close evidence for past writes.

## Deployed-history classification boundary

Decision recovery classifies retained items. The scheduler also checks committed submissions and openings for the missing-envelope case below. The operator census inventories the history independently and is read-only.

| Evidence available | Existing recovery disposition |
| --- | --- |
| Matching submission, one opening, no apply intent, confirmed invalid authority | Typed `revalidation_failed` rejection; consume the pending item only after the terminal is durable. |
| Human-labelled envelope contradicts its opening, but original receipt and opening are fully provable and unapplied | Reconstruct rejection context only; never execute or rewrite it as approved history. |
| Transient authority read failure | Preserve request, claim, and reservation for retry; an I/O error is not proof of invalid authority. |
| Existing valid terminal plus leftover pending item | Consume leftover state idempotently without another write or terminal. |
| Interrupted apply, corrupt/misbound receipt, unprovable original opening, or invalid decision origin | Preserve the original evidence for explicit recovery. A retained applying sidecar, durable intent, or ambiguous receipt prevents automatic settlement. Only a post-marker window with matching receipts, no apply intent and no retained claim, active or quarantined, can be settled, by the two rows below. |
| Audit opening without any retained pending/claim item | Restore a valid retained replay copy for owner review if available. With the staged bytes and replay copy both missing, the scheduler may issue one typed `revalidation_failed` after the original deadline under the staging and receipt checks below. |
| Audit opening whose only retained items are quarantined pending items, possibly with untrusted names | After the original deadline, under the same staging and receipt checks: if a retained copy that re-derives to the receipt's digest still replays, hold it for the owner restore path; if its replay diverges, issue one typed `evidence_diverged`; if no copy re-derives and no readable mismatched replay blob survives, issue one typed `revalidation_failed`; a readable mismatched replay blob is retained on integrity hold; if the replay cannot be decided (unreadable input, missing authority), hold and retry. Every quarantined or untrusted file is kept. |
| Audit opening whose only retained items are untrusted names | After the original deadline, under the same checks: if no retained copy or readable mismatched replay blob survives, issue one typed `revalidation_failed`; a readable mismatched replay blob is retained on integrity hold; if the bound replay copy still replays, hold it for the owner restore path; if its replay diverges, issue one typed `evidence_diverged`; if the replay cannot be decided or its authority no longer proves out, hold and retry. Only the bound replay copy is evidence: untrusted names are never read, moved or deleted. |

### Owner restoration of a damaged pending proposal

Use `POST /api/v1/threads/proposals/{id}/restore` over owner-local IPC with a JSON object containing only `rationale`, a nonblank explanation of at most 4096 UTF-8 bytes. The daemon derives the owner from the accepted connection. TCP callers receive no restore authority. A successful response includes the proposal ID, the validation audit ID, `restored: true` and `writeApplied: false`.

The daemon accepts a post-marker open window with damaged pending artifacts in quarantine, untrusted names, or both. It reads the envelope from the bound replay record. An untrusted name is never read as proposal content. The original submission, opening, byte digest, evidence hash, current policy, before images and fresh-load validation must agree. A claim, reservation, apply intent, terminal, incomplete inventory, contradictory history or indeterminate replay blocks restoration. Keep every damaged file for investigation.

With the Ward lock held, the daemon checks the census under the proposal-store lock. It commits the visibility hold and a `validation_verdict` with decision `proposal-restore` to the existing audit store together. The Ward row records the owner's authorization to republish the verified envelope and binds the proposal, rationale and checked hashes; the census exposes its ID in `restoreRows`. A separate local `coven_restore_publications` row records an exact pending name, random stage name, replay digest and `prepared` intent before each physical publication, including later publications under the same Ward receipt. The daemon synchronizes the stage, publishes without replacing an existing pending file, synchronizes the directory and then marks that identity `durable` after rechecking the receipt, replay and pending bytes. A `prepared` row is an uncertainty hold, not proof that publication completed. If publication is interrupted, the daemon reconciles matching durable pending bytes or the owner retries with the same rationale and a new publication identity after fresh validation. A different rationale is refused with `restore-conflict`; the response gives the audit ID and, as `committedRationale`, the rationale to repeat.

A temporary restoration stage is attributed to one proposal only when its exact name is bound by a committed local row and valid original Ward history. Its bytes are never treated as proof for apply or terminal settlement. That stage holds its own window while unrelated windows continue through their independent recovery paths; an unknown or malformed entry still makes absence globally ambiguous. A stage proven to be an exact prefix of the surviving bound replay may be retired during a later eligible retry, while an unprovable stage stays for investigation. Before unlink, the daemon repeats the bounded no-follow prefix proof and compares the file identity; an external same-user process can still replace a private pathname after that final check, so this is not an atomic unlink guarantee against that actor. If the replay is absent and a complete inventory finds no pending, claim, quarantine, untrusted or stage artifact, a `prepared` identity may be retired after transactional revalidation, allowing the existing post-deadline orphan close to decide the window. A live or closed proposal refuses restoration. A failed local publication-row or stage-capacity admission returns 503; the operator expansion path for row and stage capacity is in the [API reference](../reference/api.md#restoration-publication-capacity). These checks cover process interruption and restart; they do not prove physical power-loss atomicity across SQLite and the filesystem.

Restoration leaves the original opening and deadline intact. The owner can veto during the remaining window. An interruption in visibility prevents automatic approval. Once the deadline has passed, the owner can submit fresh intake and explicitly supersede the old window. A demonstrated divergence can still produce the normal typed rejection. The restore request itself never closes a window or writes a protected target.

The first writable initialization with the marker records the current highest audit row ID in store metadata. Eligibility depends on the submission row falling strictly after that boundary. Opening a pre-marker proposal after the upgrade leaves it held. For an audit-only orphan, the scheduler rechecks the matching submission and opening, derived deadline and scope, absence of further proposal history, replay copy and reservations, and the pending and quarantine inventory under the Ward write lock and durable transaction. Unattributed artifacts or failed reads prevent settlement. A successful rejection has `replay_hash_matched=false` and records no apply.

A quarantined or untrusted window is settled by the same scheduler pass, after the same receipt and staging checks (#1899). Any claim name for the proposal, live or quarantined, holds it, because an unreadable or applying claim cannot show that no write started. Untrusted names are never read as evidence. The bound replay copy and then each quarantined pending item are tried as evidence: only bytes whose SHA-256 equals the receipt's `windowReplayV1` and whose authority still proves out count. Authority proves out only while the bound replay record exists, so a quarantined intact body whose record is gone holds rather than closing. A window that kept only untrusted names settles on its bound replay copy alone (#2169): a demonstrated divergence closes it, because restoration refuses diverged evidence and the window would otherwise have no exit. *Diverged* means that the target changed, the live approval policy changed, or the regression check reports divergence. The close is final. If the target changed only briefly, submit the edit again.

The history may also hold one owner restore receipt, left by a restore that stopped before publication or by a restored file that was damaged again. Settlement accepts exactly one, and only the row a restore writes for this window: the same owner, familiar, Ward hash, targets and channel as the opening, the same evidence and envelope hashes, and a rationale that a new request would accept. While a quarantined or untrusted file remains, it changes none of the outcomes above. A second receipt, or one that does not match, holds the window.

The receipt also matters once nothing is left on disk. If the replay copy and every retained file are lost, the scheduler may settle the audit-only orphan with `revalidation_failed` after the original deadline, whether it has no restore receipt or exactly one valid receipt matching the original window. It rechecks that receipt inside the terminal transaction. A mismatched or duplicate receipt, a readable mismatched replay blob, an incomplete inventory, a reservation, a claim or an apply intent holds the window. Restoration itself remains nonterminal and never grants apply authority.

The close releases the bound replay copy, as every terminal does, and never moves or deletes a quarantined or untrusted file. The decision is made outside the write transaction and made again inside it before a close is appended. A window that cannot be decided, including through an error such as an artifact inventory past its bound, is held and logged; it never stops the scheduler pass or another window's settlement.

### Read-only operator census

```sh
coven ward audit-census --json
coven ward audit-census --max-audit-rows 100000 --json
```

This offline-capable command reads the selected `COVEN_HOME/coven.sqlite3`
without starting a daemon, initializing a profile, installing/migrating a schema,
or consulting the current familiar registry. Deleted familiars and openings
without retained proposals therefore remain visible. Only the exact canonical
`current_v030` audit schema, or an exact `current_v020` store not yet opened by
a 0.3.0 daemon, is accepted; missing, legacy, or unknown schemas produce an
explicit error, not a successful empty report.

The JSON format is `coven.ward-window-census.v1`. `complete: true` and exit status
zero mean the **bounded audit inventory completed**, not that every window is
closed or that engineering/release acceptance has been granted. Inspect
`unresolvedHistories`, each `classification`, and its `issues`. The report includes
audit row ids and proposal UUIDs, not private detail text, familiar declarations,
target contents, approval rationale, or proposal bodies.

| Classification | Meaning and permitted next action |
| --- | --- |
| `typed_terminal_recorded` | Exactly one opening and one core-valid typed terminal, with consistent familiar/target context, compatible available channels, and append order. This is not independent proof of original submission authority, replay inputs, or applied bytes. Existing recovery may consume retained leftovers idempotently. |
| `open_unverified` | No terminal; a pending/claim filename was observed. Its contents, eligibility, and authority were not validated. Use existing daemon recovery only under its own receipt and revalidation gates. |
| `quarantined_opening` / `untrusted_artifacts` | The census found retained artifacts. Preserve them for investigation; they stay on disk after any close. After the original deadline the daemon settles a post-marker window with no apply intent and no retained claim: evidence that cannot be produced closes as `revalidation_failed`, and a window whose replay diverges closes as `evidence_diverged`, whether it kept quarantined items or only untrusted names. When evidence still replays, the window is held and the owner can request restoration (#1900). |
| `orphaned_opening` | The census observed no terminal or matching artifact name. Preserve its snapshot. Only the daemon can establish post-marker eligibility, recheck the original deadline and receipts, and append the typed rejection. Legacy and ambiguous histories remain held. |
| `unprovable_apply` | Apply intent exists without a terminal. Neither current bytes nor an absent claim proves that no write occurred. Preserve intent and before-image evidence for explicit recovery. Recovery never closes it; only the owner can, as outcome unknown (see [Owner close: outcome unknown](#owner-close-outcome-unknown)). |
| `inconsistent_history` | Invalid records, missing typed closes, duplicate openings/terminals, reverse append order, apply intent outside its opening/terminal interval, or contradictory scope. Preserve the original rows; do not manufacture an approval or balancing rejection. |

Audit reads and the canonical schema fingerprint share one SQLite read
transaction. `throughAuditId` identifies its high-water mark. Pending and
quarantine observations are a **separate, non-atomic filename census**; they
never establish submission or execution authority. They do not read proposal
bodies or intentionally follow symlink entries. For a stable operational packet,
stop the daemon using its supported command and preserve a consistent SQLite
backup together with pending, quarantine, and intent evidence before inspection.
Ordinary SQLite reads may use WAL/SHM sidecars; read-only here means no audit,
schema, proposal, or authority mutations, not zero filesystem metadata activity.

The default bound is 10,000 relevant audit rows, configurable up to 100,000.
Relevant rows are openings, normative terminals, historical expiry tags, and
durable apply intents, including human no-window terminals (which are excluded
from the resulting opened-window histories). Decoded data is capped at 32 MiB
and filesystem enumeration at 4,096 entries. Exceeding any bound, an inaccessible
artifact directory, or a database read failure aborts without publishing a
partial `complete` report. There is no paging or repair mode. A larger history
requires separately scoped inventory work; do not certify it from a failed scan.

A deployed-history migration must first inventory unresolved classes and
preserve the original database and pending/intent evidence. Do not update old
rows, infer approval from final file bytes, or append rejection merely to make
counts balance. Publication of this diagnostic is not evidence that a deployed
census or manual resolution has run. Unprovable interrupted apply and orphaned
history still require evidence-backed disposition; this remaining migration
obligation is separate from the supported nine-case terminal matrix and keeps
the universal historical closure claim open. Rollback is to stop using the
diagnostic; it installs no schema or persistent state to undo.

For deterministic scheduler deadlines, use the opt-in
[Threads test clock](threads-test-clock.md). Neither the clock nor seeded
historical recovery fixtures grant protected-write authority.

## Owner close: outcome unknown

coven-threads 0.3.0 (coven-threads#144, option B) adds one typed close that is
neither an approval nor a rejection: `proposal_outcome_unresolved` with reason
`recovery_unresolved`, meaning **closed, outcome unknown, the target may have
been written**. Opening a store migrates `ward_audit` to `current_v030` (exact
v0.2.0 forward, legacy through v0.2.0). There is no automatic rollback; Threads'
explicit rollback refuses once such a close exists.

Upgrade every process that opens the store together. The first 0.3.0
process to open it (the daemon or a CLI command) migrates it, and an older
daemon still running then fails closed on its next store open
("unsupported ward_audit schema fingerprint state: current_v030") until it
is restarted on 0.3.0. A store with an open veto window migrates in place:
the rebuild keeps every `coven_window_replay` reference.

A store in which a row references a `ward_audit` id that does not exist does
not open. The check runs before the ledger is created or rebuilt, so such a
store is left as it was (unmigrated, unrepaired, and without a ledger if it had
none), and again once the schema step is over, whatever shape the store started
in. `ward_audit` is append-only and every connection keeps
foreign keys on, so a dangling reference means a lost row or damage.

Only the owner writes it, through
`POST /api/v1/threads/proposals/:id/close-outcome-unknown` on owner-local IPC.
Threads cannot tell the owner from a daemon that fills the owner fields in, so
"never automatic" is Coven's guarantee. The writer needs an authenticated
owner, which can be made only from proof that the daemon accepted the request
on its owner IPC socket (`daemon::OwnerIpcConnection`, a type with a private
field). Outside the `daemon` module the compiler enforces that for safe code:
no other module can make the proof. The `RequestAuthority::OwnerLocalIpc` value
that in-process callers pass by default is not enough, so a request through the
in-process API entry points gets `403`. The ordinary decision writer refuses
the event. Recovery, the scheduler and the reconciler do not call it.

Inside `daemon`, and against unsafe code, nothing but review stands in the way,
helped by a source test. The test pins the spelling of every code line under
`src/` that names the proof type, the field that carries it or the daemon's API
entry point, requires the one construction to sit in the socket dispatch, and
fails if anything outside the route names the writer's module, aliases
included, or the route itself. It catches the ordinary ways of adding a second
construction, an alias or a second caller. It is a tripwire, not a proof: it
does not see code pulled in from outside `src/`, code hidden behind a comment
marker, or a new caller inside `daemon` that hands the dispatch function the
owner guard itself. Closing that last gap means minting the proof where the
listener accepts the connection, which is not done here.

The close is offered only for a window Coven holds:

- the original deadline has passed;
- there is no terminal, no `apply_audit` row, and no pending proposal or live
  claim (those remain the ordinary path's). A persisted audit reservation left
  by a crash is not a decision in flight: the close releases it, as the
  ordinary terminals do;
- and either an apply intent row or a retained applying sidecar shows a write
  may have started (`interrupted_apply`), or the submission receipt is at or
  before `store_meta.threads_window_durability_v1` and nothing at all remains of
  the proposal on disk (`pre_marker_history`).

Post-marker windows without an intent stay with automatic orphan settlement, and
quarantined or restorable windows stay with recovery and the owner restore path.

Under the Ward write/audit lock and one durable `IMMEDIATE` transaction, Coven
reads the proposal's committed rows with their ids, observes the proposal's
pending, claim and quarantine names under the proposal store lock (which every
rename between them takes, so a decision in another process cannot be missed
mid-rename), refuses a missing or non-canonical durability marker, builds the attestation
(the marker's audit id, a SHA-256 of the owner request, the opening's replay
hash). The request digest is taken over a domain tag, the proposal id, the
authenticated owner and the rationale, not over the request bytes, so the same
request in another JSON spelling is the same request. Coven then calls
`check_owner_attested_close` with the authenticated owner, and appends the row
bound to the opening's stored familiar, hash, targets and channel. It never
touches the target bytes, the intent row or any retained artifact. Repeating
the same request returns the committed close; a different request is refused,
and the store's single-terminal trigger keeps concurrent writers to one close.

Three limits are known and left as they are. None lets anything but an
explicit owner command write the close.

- **The durability marker is written whenever it is absent.** Store
  initialization sets it to the highest audit id whenever the row is missing,
  which is how a store from before the marker gets one. A marker lost from a
  populated store is therefore replaced at the next process start with a
  later boundary. Automatic orphan settlement then holds the windows before
  it, which fails closed. The owner close does not: it becomes available for
  those windows as `pre_marker_history`, so the owner's eligibility widens,
  still by explicit owner command only. Nothing deletes the row, and within
  one process a missing marker refuses the close. The marker is shared with
  orphan settlement, so a change belongs with that work.
- **One artifact name that cannot be attributed makes the inventory ambiguous
  for every window.** Orphan and quarantine settlement then settle nothing and every owner
  close is refused with `close-outcome-unknown-artifacts-ambiguous`, until the
  entry is dealt with. More than 4096 entries is an error. The rule is shared
  with orphan and quarantine settlement: a partial inventory cannot establish
  absence.
- **A full ledger refuses the close with a generic error,** not
  `507 ward_audit_capacity_exceeded`. No row is written.

