---
source_adjacent_reason: "Documents the archive precondition and retained session behavior checked by scripts/onboarding-docs-test.mjs."
summary: "Archive a non-running session."
read_when:
  - Looking up archive
title: "coven archive"
description: "Reference for coven archive: hide a non-running session from the active list while preserving its record and append-only event log."
---

## Usage

```bash
coven archive <session-id>
```

Archive is for completed, failed, killed, or orphaned sessions that you want out
of the active list without deleting their history.

## Behavior

Archive refuses a running session. Let the harness finish or use [`coven kill <session-id>`](./cli-kill.md) to stop it before archiving.

For a non-running session, archive sets the session's `archived_at` timestamp and
preserves the session record plus append-only event log. The session disappears
from the default `coven sessions` view, but it is still available through:

```bash
coven sessions --all
coven sessions --all --plain
coven sessions --all --json
```

Use `coven summon <session-id>` when you want the archived session back in the
active list and want to replay it.

Archive is not a privacy delete. If the event log contains data you no longer
want in the local store, `coven sacrifice <session-id> --yes` can delete it only
when the session is eligible, non-running, and has no adopted/reserved
evidence. Adopted/reserved sessions remain retained; O3 provides no
retention/fence release.

## Related

- [Session lifecycle](/SESSION-LIFECYCLE)
- [Sessions](/reference/cli-sessions)
- [Summon](/reference/cli-summon)
- [Sacrifice](/reference/cli-sacrifice)
