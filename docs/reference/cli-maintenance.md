---
summary: "Repository maintenance fences and scoped worktree evidence."
source_adjacent_reason: "Documents the maintenance CLI wire format consumed by the Cave lifecycle guard."
read_when:
  - Coordinating a worktree or branch deletion with live Coven sessions
  - Integrating a maintenance client such as Coven Cave
title: "coven maintenance"
description: "Reference for the fenced maintenance gate shared by Coven sessions and claim mutations."
---

`coven maintenance` creates a repository-wide exclusion window below the Git
common directory. Unlike a worktree-local lock, every Coven worktree, direct
CLI session, and daemon-backed session uses the same writer-intent registry.

```sh
# Start a fence. Keep both values: generation is required to renew or release.
coven maintenance acquire cave-delete-42 --wait-ms 5000 --json

# Before each destructive boundary, renew and require phase=held.
coven maintenance heartbeat cave-delete-42 <generation> --json

# After post-verification, release the exact fence.
coven maintenance release cave-delete-42 <generation>
```

The acquire result is either `held` (no writer remains) or `draining` with a
list of active writer intents. Publishing `draining` already rejects new
writers, allowing the owner to wait for previously-started sessions and claim
mutations without admitting another one. Owners are fenced by a random
generation and an expiry deadline. Heartbeat and release reject a different or
expired generation; malformed owner or writer records also fail closed.

When a maintenance client runs inside a Coven-managed harness, Coven
automatically supplies a generation-bound participant capability for that
session. The owner excludes only the exact supervisor-owned writer generation;
all other existing writers must drain before the fence can be released. This
capability is internal to the maintenance protocol, not a user-facing
credential, and it must never be copied into logs or persisted in session
metadata.

Direct `coven run`, `coven patch`, daemon `POST /sessions`, and claim
`acquire`, `release`, `heartbeat`, and `canary` register renewable writer
intents before their mutation/launch path. A daemon session retains the intent
until its child exits. Session launch errors caused by an owner are returned as
HTTP `423 maintenance_locked` with structured owner details for clients.

The protocol coordinates one shared Git common directory. It cannot stop raw
Git commands, uninstrumented harnesses, or a separate clone on another host;
those callers must use a supported Coven launch path (or the same maintenance
protocol) to participate.

## Scoped worktree evidence

From a checkout of the same repository, request evidence for one worktree, its current branch and each audited commit. Include the current worktree HEAD.

```sh
coven maintenance evidence --repository owner/repo --worktree /absolute/path/to/unit --branch feature/topic --head "$head" --json
```

The version 1 response binds the producer identity and version to the requested repository, path, branch and heads. Runtime evidence includes session IDs, project roots and statuses for the candidate, branch claims, repository surface occupancy, and a count of observed process working directories. A missing store, an unresolved claim binding or an incomplete host observation is listed in `runtime.missingSources`. Surface and process occupancy omit owner names and unrelated paths.

The producer uses authenticated GitHub REST through `gh` to collect per-commit PR associations and search across accessible base repositories for the branch and audited commits, including closed drafts. Check each association’s `complete` field and `headSearch.incomplete_results`. Missing credentials, failed requests, ambiguous PR records and incomplete pagination require the consumer to retain the worktree. A successful command can report incomplete evidence. The consumer checks every required source and current authorization before retirement.

## Missing checkout and branch-only evidence

Run from a surviving checkout of the same repository. Supply a canonical missing child of the primary checkout’s existing `.worktrees` directory. Supply the full former commit in both head arguments and a lowercase SHA-256 of the review scope during planning or of the approved manifest during execution.

```sh
coven maintenance evidence --repository owner/repo --worktree "$former" --branch feature/topic --head "$head" --absent-head "$head" --transaction "$digest" --json
```

The direct local branch must still point to the expected commit. Only for post-deletion verification, append `--branch-deleted` to require a missing ref instead. Both modes verify the commit object and recheck repository identity, registrations, path and ref state around collection. Neither mode reconstructs history or proves that a removal was authorized. Retain the original guard receipt, local recovery roots and operation journal independently.

Check `absentWorktreeVersion: 1`, the canonical `commonDir` and every field of `scope.absence` (absentHead, transaction, branchDeleted). A registered request omits scope.absence. Missing-path queries disclose no session rows. An unresolved session at or below the former path makes session coverage incomplete. Require all runtime and pull evidence as above, fresh workflow checks, a maintenance lease and exact authorization before any mutation. An older producer, a mismatched response or unavailable coverage requires preservation.
