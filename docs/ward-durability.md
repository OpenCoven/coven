---
title: "Ward power-loss durability"
summary: "Ward acknowledgment barriers, proposal recovery guarantees, and platform limits."
read_when:
  - Changing protected proposal persistence or recovery
  - Investigating missing Ward audit evidence
source_adjacent_reason: "Documents the cross-file durability protocol implemented in coven-cli's Rust authority layer."
---

# Ward power-loss durability

Protected proposal approvals use this order:

1. Commit the scheduled submission recovery binding durably before publishing
   its pending file. Commit its submission receipt before acknowledging staging.
2. Commit the decision's Ward audit reservation, and any purpose bound to a new
   decision request, in a FULL barrier before publishing the decision claim.
   A retry after power loss therefore reuses that reservation instead of
   quarantining the claim as `decision-origin`. If the barrier fails, no claim
   is published and nothing is applied.
3. Sync the claim contents and its directory after publishing or renaming it.
4. Commit the apply intent with SQLite `synchronous=FULL` before swapping targets.
5. Sync each installed target and its retained parent directory. New directory
   components are published with checked parent barriers. Rollback also syncs
   restored contents and namespace before reporting a completed rollback.
6. Commit apply audit rows, protected baselines, and the approval terminal in one
   FULL transaction. Rejections and veto terminals also use durable transactions.
7. Check the database directory barrier, then remove the claim with a checked
   directory barrier, before returning success.

Recovery repeats the evidence and claim barriers before applying. An idempotent
terminal retry forces a new FULL commit and checks the database directory again:
COMMIT may have succeeded even when its following directory barrier failed.
A reported barrier failure never means that a preceding rename or commit did
not happen. Retained intent/claims and terminal evidence drive reconciliation.

For new scheduled veto windows, the daemon commits a private copy of the exact staged envelope in `coven_window_replay` in the same FULL transaction as the submission receipt. The receipt's `windowReplayV1` field binds the copy by SHA-256. The private copies share the pending store's count and byte limits as a separate storage budget. A missing envelope reserves its count and bytes against new pending admissions so later requests cannot displace its recovery. Committing a terminal row releases the corresponding copy. A pre-upgrade submission without the versioned binding stays on its original recovery path.

The scheduler and the owner listing, detail, and veto routes can restore the bound bytes for an opened proposal whose pending file disappeared. It verifies the original submission and opening, checks for competing claims, quarantined artifacts, reservations, apply evidence and prior terminals, and durably records the interruption before publishing the file. The owner can veto through the usual revision-checked route before the original deadline. The restored proposal view carries `automaticSettlementBlockedReason` with value `proposal-window-visibility-interrupted`. The original timestamps alone cannot establish how long the proposal was reachable. After the original deadline and minimum visibility interval, the scheduler checks for replay failures. The decision path repeats its authoritative checks and can record a typed rejection when replay fails. A matching replay leaves the proposal on hold across restarts because the interruption precludes automatic approval. The audit census continues to inspect state read-only.

After the original deadline an owner can replace a restored proposal whose replay still matches. Read its ID and revision from the owner-local proposal list. Submit the same edits and writer through `POST /api/v1/familiars/{familiar}/edits`, adding `"freshIntakeFor": {"proposalId": "<original UUID>", "expectedRevision": "<reviewed revision>"}`. This requests a new scheduled veto window. If the intake response is lost, repeat that request over owner-local IPC. The daemon reconciles interrupted publication and returns the committed replacement ID for an exact retry. HTTP 202 on a retry acknowledges submission; read the replacement to learn its current state.

Review the replacement and its revision, then post the original revision, `replacementProposalId` and `replacementProposalRevision` to the original proposal's reject route. The active replacement must have fresh intake at or after the original deadline and its own open veto window. The old close records the owner, replacement ID and revision. A retry naming a conflicting replacement receives HTTP 409. The replacement retains its own veto, replay and terminal history.

Older daemons do not understand the new receipt detail and can quarantine outstanding versioned windows after downgrade. Finish or retain those histories with the producing version before rollback.

Direct (non-proposal) Ward writes sync installed targets, then commit their
Gate-4 audit rows and any applied protected baseline advances in one FULL
transaction, followed by the checked database-directory barrier, before
reservation release and HTTP 200. A failed audit insert, COMMIT, SQLite sync or
directory barrier retains the reservation and returns `audit_persist_failed`;
a failed baseline advance returns `ward_baseline_advance_failed`. Both report
`writeApplied: true` and `retrySafe: false`. An audit or baseline failure rolls
back both DB effects. A failed directory barrier follows COMMIT, so its evidence
may already be committed and durable. The audit reservation is acquired and
released with NORMAL commits: power loss after a failed SQLite sync can drop a
retained reservation, and power loss after an acknowledged write can resurrect
a released one as held capacity. Neither grants authority. This acknowledgment guarantee
does not close the pre-audit crash window: an unacknowledged direct write may
have installed target bytes without audit evidence. The direct API continues
to refuse Tier-0 edits; these barriers grant no additional write authority.

Legacy staging syncs its pending file, then commits `proposal_submitted` in a
durable transaction before HTTP 202. A receipt failure may leave a pending file,
but never acknowledges staging. Existing legacy validation and quarantine rules
still apply.

New Coven-owned home/workspace hierarchies use per-parent
`.coven-directory-publications` registries. A marker precedes each mkdir and is
removed only after child and parent sync succeed. Process-crash retries finish
marked publications before creating descendants. Existing unmarked ancestors
are the trusted initialization boundary; they need no write access to their own
parents. Marker basenames use filesystem comparison rules, and Windows verifies
that the registry has the same case-sensitivity setting as its parent.
The census treats a real registry directory in `pending` as bookkeeping;
files or symlinks under that name remain unattributed artifacts.

## SQLite policy

Ordinary session/event connections retain `synchronous=NORMAL`. The scoped
Rust helper temporarily selects FULL for authority transactions, rejects a
nested NORMAL transaction, and restores the original mode after commit, error,
or unwind. An already durable outer transaction owns the final barrier.
`fullfsync=ON` enables SQLite's stronger macOS sync calls, including checkpoints.
The locked bundled SQLite build does not disable sync or directory sync.

[SQLite's WAL documentation](https://sqlite.org/wal.html#performance_considerations)
and [synchronous pragma](https://sqlite.org/pragma.html#pragma_synchronous)
distinguish NORMAL's consistent but potentially lost commits from FULL's
per-commit WAL barrier. A daemon exit alone does not model power loss: the OS
page cache survives it, and graceful connection close may checkpoint the WAL.

## Filesystem contract

On Unix, checked Rust file/directory `sync_all` calls use `fsync`, or
`F_FULLFSYNC` on macOS. Ward keeps the target directory and file identities
open across replacement and sync. Directory barriers reopen `.` relative to the
retained handle with read access because Linux `O_PATH` handles cannot be synced.
The private proposal store retains its
existing assumption that its trusted home/parent path is not concurrently
replaced by another process; target containment still uses anchored handles.

On Windows, regular files are reopened through their retained handles for
flushing. Directories use an empty-name `NtCreateFile` relative to the retained
handle, followed by checked `FlushFileBuffers`. This avoids reopening a replaced
pathname and does not require administrator volume access. This durability
path requires NTFS: [MS-FSA 2.1.5.7](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/0de7dc40-9627-437e-a4df-c4696cdc3d02)
and [product behavior note 80](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/4e3695bd-7574-4f24-a223-b4679c065b63)
specify directory persistence and identify other filesystem implementations
that may return success without flushing directory structure.

These guarantees depend on storage honoring successful sync requests. Unsupported
or failed barriers return errors; hardware that lies about completed flushes,
filesystem corruption, and external deletion are outside this protocol.

## Deterministic coverage

The test VFS delegates to native SQLite and captures database/WAL bytes only at
successful `xSync` calls. Tests freeze those images before closing connections,
then restore them while keeping the target and claim files. A deliberately
unsynced NORMAL write must disappear, proving the lost-suffix model is active.

The approval matrix covers legacy, human, rationale, veto-window, automatic,
and newly created targets at intent-before-write, apply-before-finalization,
finalization-before-cleanup, and acknowledged-success boundaries. It verifies
intent/terminal survival, exactly-once recovery, and the veto-window census's
unresolved versus typed-terminal classifications. Additional tests cover
submission recovery, baseline/terminal atomicity, SQLite sync errors, directory
sync errors, mode restoration, and retained directory identity after a rename.
Direct-write cases cover pre-audit and acknowledged cuts, plus failed SQLite
and database-directory syncs. Legacy staging cases cover acknowledgment,
receipt-insert failure, and failed receipt sync while retaining the pending file.
Decision cases cut after the claim is published and before the apply intent,
for scheduled and legacy proposals. The retry reuses the surviving reservation
and applies once. A failed reservation sync leaves the proposal unclaimed and
unchanged.
The direct API refuses Tier-0 edits, so the protected-baseline branch of the
direct evidence transaction is tested at the persistence boundary with a
synthetic report: a forced baseline failure after audit insertion leaves
neither effect, and the positive branch survives the lost-suffix cut.

Real-daemon journeys in `threads_e2e` repeat the direct and legacy cases through the ordinary edits endpoint over owner IPC. They need the `threads-test-clock` feature, which also compiles a synthetic power-loss fixture into the test daemon. Builds without that feature, including the current release CLI artifact builds, contain neither. Selecting Cargo's release profile alone does not disable an explicitly enabled feature. The fixture activates only from an owner-private `test-fixtures/ward-power-loss/` directory in the daemon's own home, and its owner-IPC control requires the fixture capability and names no paths. It observes exactly `coven.sqlite3` and its WAL, starts from a TRUNCATE checkpoint, and can fail the next store sync or post-COMMIT store-directory barrier once. The fixture refuses that checkpoint as not quiescent until the daemon's startup store, which checkpoints after readiness, has closed, and whenever another connection blocks it or commits behind it; a journey waits for it to be accepted. A journey's power cut freezes the synced images, terminates the daemon and restores only those images before restarting it. The journeys verify that acknowledged direct audit rows and legacy receipts and pending bytes survive, that the unsynced tail disappears, and that injected failures never acknowledge and recover coherently.

Only the database and WAL images undergo simulated loss. Target and pending files are retained; their byte assertions establish consistency with the recovered database state, not an independent filesystem power-cut proof.

These are deterministic protocol tests, not physical power-cut certification.
