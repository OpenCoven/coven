---
name: coven-cloud-maintainer
description: >
  Coordinate, checkpoint and resume OpenCoven/coven issue work across local
  worktrees, separate Cloud VMs and later sessions, using GitHub issues as the
  only durable state. Use before editing an issue, at every delivery
  milestone, when pausing, and when resuming work another session started.
version: 1.1.0
tags: [github, checkpoint, handoff, cloud, opencoven, coven]
---

# Coven cloud maintainer

A session on a Cloud VM shares nothing with a session on a laptop: not the
filesystem, not the git common directory, not the claim registry, not the chat.
The only state both can read is GitHub. This skill defines how to read and
write that state so any later session can pick work up without hidden context.

## What this skill composes

It adds one layer, coordination across environments, and defers everything
else. When it seems to disagree with one of these, the other document wins.

- [`AGENTS.md`](../../AGENTS.md): claims, task worktrees, branch and PR
  workflow, local gates and the Policy guard, attribution.
- [`docs/work-tracking.md`](../../docs/work-tracking.md): GitHub issues are the
  sole work tracker. This skill adds no database, cache or lock service.
- [`skills/pr-agent`](../pr-agent/SKILL.md): the readiness packet in the PR
  body. A checkpoint links the PR; it does not replace the packet.
- [`skills/coven-parallel-work`](../coven-parallel-work/SKILL.md): the
  same-machine protocol (worktree isolation, claims, hooks). In this repository
  the AGENTS.md worktree layout and `coven claim` are its implementation.

## Which signal covers what

| Signal | Visible to | Tells you |
| --- | --- | --- |
| `coven claim status` | worktrees sharing this checkout's git common directory | another session in *this checkout* is editing |
| Issue assignee | everyone | who is accountable; every session may run as the same account, so it is not a session lock |
| Latest checkpoint comment | everyone | which session and environment worked last, its branch and full SHA, what comes next |
| Open PR for the issue | everyone | the delivery vehicle to reuse instead of opening another |

Two rules follow, and neither has exceptions:

1. A local claim is never a cross-VM lock. Acquire it anyway, because other
   worktrees of the same checkout rely on it.
2. An empty claim registry never means the issue is unowned. A checkpoint from
   another ENVIRONMENT posted less than two hours ago means the work may be live
   elsewhere: comment on the issue and coordinate before editing. After that
   window, resume and say so in your first checkpoint.

## Before editing: the conflict check

Use REST, not GraphQL: the GraphQL quota is shared by every session on the
account and runs out first.

```sh
gh api repos/OpenCoven/coven/issues/<N>                              # state, assignees, body
gh api --paginate 'repos/OpenCoven/coven/issues/<N>/comments?per_page=100'      # latest checkpoint
python3 scripts/delivery/checkpoint.py conflicts --issue <N> --owner "<GitHub login>" --environment "<this environment>"
```

`conflicts` gathers read-only state (issue, comments, all PRs, `git ls-remote
--heads origin`, `coven claim status`) and exits 4 on a blocking finding:

- `open-pr`: an open PR names the issue in its branch, title or body. Reuse it.
- `local-claim`: another agent in this checkout holds `issue-<N>`.
- `recent-checkpoint-elsewhere`: rule 2 above.

A different assignee, closed issue, unreadable registry or API page, invalid latest checkpoint or changed checkpoint head also blocks automatic clearance. An expired claim never transfers GitHub ownership. Inspect remote branches without PRs and previous closed PRs before allocating. Divergent branch names
are matched by issue number. A duplicate whose branch, title and body never
mention the number can only be found by keyword:
`gh api 'search/issues?q=repo:OpenCoven/coven+is:pr+<keywords>'`.

Then follow AGENTS.md: create or enter the task worktree, run
`coven claim acquire issue-<N>` inside it, and assign the issue if nobody is.

## Checks

The check surface is `scripts/dev-verify.sh`:

```sh
bash scripts/dev-verify.sh --quick   # while iterating: pins, fmt, check, secrets, privacy
bash scripts/dev-verify.sh --pr      # before every push: adds clippy, workspace tests, the CI Policy guard inventory, dependency audit
bash scripts/dev-verify.sh --full    # native, release-sensitive or feature-suite changes
bash scripts/dev-verify.sh --pr --plan   # print the plan and skips; never reports PASS
```

Put the exact command and its final `Local <tier> result: <n>` line in CHECKS,
plus any focused suite you ran. A missing tool fails its check (exit 127):
record it under BLOCKERS rather than dropping to a lower tier. A local pass is
not CI acceptance, and CI evidence is a run URL, never "should pass".

## The checkpoint

Post one checkpoint, in one fenced `checkpoint` block, at every material
milestone: the plan, before a push, PR opened, CI result, blocked, paused,
merged, verified on main. Prose, tables and links go around the block.

````markdown
```checkpoint
ISSUE: #1451 (parent #1444)
OWNER: @BunsDev; claude-code session; claim issue-1451 in worktree coven-1451-cloud-maintainer
ENVIRONMENT: local macOS arm64 worktree, not a managed Cloud VM
BRANCH: feat/1451-cloud-maintainer-skill
FULL_SHA: <40-character commit>
TREE: <40-character tree of that commit>
PR: none
COMPLETED: checkpoint schema and validator; conflict check
CHECKS: `bash scripts/dev-verify.sh --pr` -> Local pr result: 0
  `python3 scripts/delivery/checkpoint-test.py` -> OK
DECISIONS: none
BLOCKERS: none
NEXT: rerun preflight on the verified head before publishing
```
````

| Field | Rule |
| --- | --- |
| ISSUE | starts with `#<n>` or `owner/repo#<n>` |
| OWNER | the accountable login and the session/claim identity |
| ENVIRONMENT | where this ran; say plainly when it is not a managed Cloud VM |
| BRANCH | one branch name, or `(detached HEAD)` |
| FULL_SHA | the full 40-character commit; short SHAs are rejected |
| TREE | required for strict recovery, optional when reading historical checkpoints |
| PR | `none`, `#<n>` or a pull request URL |
| COMPLETED | acceptance rows done, with evidence links |
| CHECKS | exact commands and results; failures and skips included |
| DECISIONS | owner or design decisions taken; `none` if none |
| BLOCKERS | each blocker and who can clear it; `none` if none |
| NEXT | the first exact action or the human decision needed; never `none` |
| FILES | optional: files changed |

Continuation lines are indented. OWNER, ENVIRONMENT, CHECKS and NEXT cannot be
`none`. Never put tokens, home-directory paths or raw tool stderr in a
checkpoint. Validate before posting:

```sh
python3 scripts/delivery/checkpoint.py render --from-git ISSUE='#<N>' OWNER=... ENVIRONMENT=... PR=none \
  COMPLETED=... CHECKS=... DECISIONS=none BLOCKERS=none NEXT=... > checkpoint.md
python3 scripts/delivery/checkpoint.py validate checkpoint.md
```

Older free-form checkpoints predate the block. `checkpoint.py audit <file>`
lists which fields one names and which it lacks; treat a missing field as
unknown, never as "none".

## Delivery path

Check it before long work, so a missing remote or credential surfaces before
hours of work depend on it, and again before publishing:

```sh
python3 scripts/delivery/preflight.py --issue '#<N>' --owner '@<login>' --environment '<public description>'
```

Preflight reads repository state, allocator inventory, authentication status and GitHub REST. It does not publish or use GraphQL. A fresh task with no commits reports `no-changes`. Inspect the other diagnostics before doing long work and rerun after committing.
The verdict is one of:

- `delivery: pr`: publish normally, with the [`pr-agent`](../pr-agent/SKILL.md) packet.
- `delivery: pr-degraded`: a PR is still possible, but only through the printed
  fallback.
- `delivery: handoff` (exit 5): no PR can be opened from here. Hand off.

| State | Level | Recovery it prints |
| --- | --- | --- |
| `missing-remote` | block | add `origin`, or deliver the patch and bundle |
| `missing-tool` (no `gh`) | block, or degraded with `COVEN_PUBLICATION_INTEGRATION` set | restore the CLI or hand off to a maintainer who can run the helper |
| `missing-auth`, `missing-push-permission` | block | `gh auth login` by someone with push access; never a broad token |
| `graphql-rate-limit` | degraded | use REST to read checks and create a draft after guarded publication. Wait for quota and authorization before using GraphQL |
| `rest-rate-limit` | block | wait for the printed reset, then rerun |
| `merge-queue-405` | degraded | `gh pr merge <n> --match-head-commit <sha>`, never a REST merge |
| `missing-workflow-scope` | block | `gh auth refresh -h github.com -s workflow`, or use an authorized SSH origin with the helper |
| `detached-head`, `on-default-branch` | block | `scripts/task-worktree.py create`, then `merge --ff-only <sha>` in the new worktree; never a raw branch, never publish from `main` |
| `allocation-capacity` | block | the allocator is full: free a slot as `docs/development/worktree-lifecycle.md` describes, then rerun |
| `non-fast-forward`, `network`, `unknown-failure` | block | reconcile, retry, or hand off as printed |

### Publish and recover

Check issue ownership, the latest checkpoint, all open PRs, branch identity and a clean checkout. Record the verified SHA and branch before the gate. For example, after filling in the issue number, run the following from the claimed worktree.

```sh
branch=$(git branch --show-current) &&
sha=$(git rev-parse HEAD) &&
git fetch origin main &&
bash scripts/dev-verify.sh --pr &&
python3 scripts/task-worktree.py publish --issue "$number" --expected-head "$sha" --expected-branch "$branch"
```

Inspect every failure and require `Local pr result: 0`. The helper checks the expected identity under the allocation lock. Rerun preflight after publication. Reuse a matching PR. Only create a draft through REST once the exact remote head and absence of overlapping work are confirmed. Review the rendered body first. For a ready PR with required approvals and green checks, queue the verified SHA with `--match-head-commit` only when authorized to use GraphQL. Confirm the landed tree independently before cleanup.

For a failure, pass `--observed <file>` to classify the output locally. For a blocked or degraded delivery, supply public `--owner`, `--environment`, `--checks` and a fresh `--handoff-dir` outside the checkout. Artifacts carry committed work only. Check the reported hashes and verify the bundle from a checkout containing the prerequisites. No delta produces no bundle. A missing base produces a full bundle without a patch. A bundle error exits 6. Keep artifacts private and record an authorized retrieval method. Complete and validate the checkpoint before posting.

## Pausing

1. Preserve committed work through guarded publication when verified. For an unpublished branch, record the base, artifact digest, availability and blocker explicitly. A SHA alone cannot recover an unreachable object.
2. Post the checkpoint with the next executable action, including CI or review status. Release `issue-<N>` from the same worktree on a deliberate handoff.

## Resuming without hidden context

1. Read the latest issue checkpoint, assignees, comments, PR timeline and remote refs. Run the conflict check. Coordinate any overlap first. An existing PR identifies work to resume only after ownership is resolved.
2. Fetch current main and the exact task ref without creating tracking refs for PRs. Check the live identity before trusting completed work. Use a private temporary file for the checkpoint body.

```sh
git fetch origin main &&
git fetch origin "refs/heads/$branch" &&
sha=$(git rev-parse FETCH_HEAD) &&
tree=$(git rev-parse "$sha^{tree}") &&
python3 scripts/delivery/checkpoint.py validate "$checkpoint" --issue "$number" --branch "$branch" --head "$sha" --tree "$tree"
```

3. Exit 3 means stale evidence. Compare both histories and invalidate affected checks. For a missing ref, recover from the verified bundle or merged PR, or ask the owner for the missing objects. Reconstruct missing historical tree evidence before proceeding. Never infer delivery from a missing branch.
4. Use the owned checkout or allocate with `task-worktree.py create`, enter it and acquire the issue claim. Restore the verified commit by fast-forward when possible. If main advanced, preserve both histories and reconcile before rerunning the gate. Never overwrite another checkout or reuse a branch belonging to another session.
5. Post the checkpoint link and resumed SHA. Before publication, after publication, during CI and during review, rerun preflight and inspect current checks and review state. Continue from the first unfinished action. A queue entry still needs a verified merge.
