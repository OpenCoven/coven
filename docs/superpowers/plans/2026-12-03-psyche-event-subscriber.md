# Psyche event subscriber implementation plan

Implement the owner-local subscription described in [Psyche #97](https://github.com/OpenCoven/psyche/issues/97) and tracked in [Coven #1883](https://github.com/OpenCoven/coven/issues/1883). A pinned Psyche executable supplies redacted events. Coven acknowledges a contiguous prefix in SQLite. The existing signed receipt determines the terminal outcome.

## Wire and storage

The new owner-local action `coven.automations.psyche.events.v1` takes the invocation profile, adoption key, execution ID, page limit from 1 to 8, and an explicit reset flag. The subscriber reads the original packet and constructs a bounded query for the pinned binary. The stream identifier hashes the RFC 8785 encoding of the producer instance, invocation key, attempt ID, execution ID and request digest. The page carries at most three distinct observations in v1. Their defined order is reserved, result available and receipt verified.

A checkpoint stores the authenticated stream ID, UTC-day epoch and acknowledged sequence for each original adoption key. Each accepted response includes the complete acknowledged prefix so callers can recover a lost response. An explicit reset requests the whole prefix to compare against retained progress. A missing observation in a restored host, changed execution, malformed page or concurrently advanced checkpoint preserves the previous acknowledgement.

## Implementation and review

- [ ] Exercise the action through the normal daemon before implementation. Keep the unsupported-action failure and initial host count.
- [ ] Add strict bounded event-page decoding in `psyche_bridge/host.rs` and exact correlation, order and epoch checks in `psyche_bridge/events.rs`. Refuse duplicate fields, widened events, discontinuities, false pagination and an unknown major.
- [ ] Commit cursor progress after the host read in a short SQLite transaction that rechecks the expected checkpoint. Test cold resume, lost response, duplicate reset, concurrent reads, expiry, foreign stream and stale host state.
- [ ] Check the installed binaries with a disposable owner-local daemon. Read one page, restart, finish the stream, verify the signed terminal receipt and read the host count. Run the focused bridge tests and the repository PR gate.

Rollback stops calling the new action. Store the subscriber checkpoint in an optional table with a separate validated fingerprint. The earlier bridge retains access to its original attempt, admission and receipt evidence.
