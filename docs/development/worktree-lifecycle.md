---
title: "Task worktree lifecycle"
summary: "Bounded allocation and ownership-preserving pruning for shared Coven checkouts."
source_adjacent_reason: "Defines the repository task allocator and shared checkout cleanup contract."
---

# Task worktree lifecycle

Run `python3 scripts/task-worktree.py inventory` at session start and after delivery. Fetch origin before making a decision based on remote counts. The budget is 24 linked task worktrees, 36 local branches excluding `main`, and 48 origin branches excluding `main` and symbolic `HEAD`. Detached, locked and missing worktree registrations count because they still need an explicit disposition. These are repository coordination limits, not a runtime authority policy.

The inventory also reports `stray remote refs`: remote-tracking refs under `refs/remotes/<namespace>/` whose namespace is neither `origin` nor a configured remote, meaning one with a `remote.<name>.url`. Their limit is 0. A default fetch or prune of a configured remote does not reconcile them, so they accumulate unseen and crowd every branch picker. A custom refspec that maps a configured remote into another namespace still produces stray refs. A configured non-origin remote such as `upstream` is not stray, and its refs do not count toward the origin budget. `check` and `create` refuse while any stray ref exists; existing work and `publish` are unaffected.

## Local issue evidence

Use the same private issue directory from every worktree. Keep each attempt in a fresh subdirectory to protect earlier results. Never create sibling `coven-<N>-evidence` directories.

```sh
evidence=$(python3 scripts/task-worktree.py evidence-path --issue 42) || exit 1
attempt=$(mktemp -d "$evidence/attempt.XXXXXXXX") || exit 1
python3 scripts/task-worktree.py inventory
python3 scripts/task-worktree.py evidence-prune --dry-run
```

Inventory reports legacy sibling names alongside the main checkout and logical file bytes under `~/.local/share/opencoven/evidence/coven/`. Review usage above 25 MiB per issue or 500 MiB total. These soft limits never block allocation. Links and special files are skipped and reported.

Keep first failures, reproduction steps and patches, exact revisions, summaries, hashes and unique recovery material. Use temporary storage for builds and scratch clones. After verified delivery, remove your reproducible binaries and disposable scratch data once you have checked for unique work, active use and outstanding acceptance requirements. Record the disposition and any remaining owner or blocker on the issue without publishing private paths.

After merge, rerun inventory and the dry run. The latter reads GitHub issue state through `gh api` and flags completed issues for review 30 days after closure. It never deletes anything. Check current ownership, claims, processes, linked work, acceptance and recovery needs before pruning. Preserve unresolved or unique evidence regardless of age or size. Hold anything with uncertain status for owner review.

## Allocate

Inspect open PRs and `coven claim status`, fetch current main, then allocate through the shared helper:

```sh
git fetch origin main --prune
python3 scripts/task-worktree.py create --issue 42 --branch fix/42-example --path /tmp/coven-42-example
cd /tmp/coven-42-example
coven claim acquire issue-42
```

The helper holds a common-Git-directory allocation lock while it reads counts and creates the branch/worktree at `origin/main` without upstream tracking. It refuses an existing destination, an invalid branch or missing base, a held allocator lock, any stray remote ref, and any projected budget excess. It never deletes existing work to satisfy a budget. Inspect the lock's recorded PID and owning issue before recovering a lock left by a terminated process; a timestamp alone is insufficient evidence. If claim acquisition fails after allocation, stop and reconcile ownership; do not start implementation.

Existing work can continue when counts already exceed the budget. Additional allocation is refused until cleanup makes room. A limit change requires an issue-backed reviewed policy change. All repository agents must use the helper; raw Git remains capable of bypassing this cooperative repository policy, so the allocator cannot constrain an unrelated external Git client.

## Own your build folders

Record each Cargo build folder before building, from the claimed task worktree. That includes a custom `CARGO_TARGET_DIR` outside the checkout:

```sh
python3 scripts/task-worktree.py build-register --issue 42 --familiar <name> --session <id>
python3 scripts/task-worktree.py build-register --issue 42 --familiar <name> --session <id> --path "$CARGO_TARGET_DIR"
python3 scripts/task-worktree.py build-list
```

A record holds the issue, familiar, session, worktree, claim owner, path and review date, which defaults to 14 days ahead. Records live in `task-builds/` in the common Git directory, so every worktree sees them. A folder that already exists must carry Cargo's `CACHEDIR.TAG`; do not create it yourself, because Cargo writes the tag only when it creates the folder. Registration refuses overlapping folders, symlinked paths, Coven state, retained material such as `evidence/`, `artifacts/` and `recovery/`, and any path in a checkout that Git tracks or does not ignore.

`build-list` is read-only. It moves a folder to `review` when its claim is missing, expired or held by another session, its worktree is gone, its review date has passed, or its removal was interrupted. It also names worktree `target` folders that nobody registered. Review means a person must decide. Age, an expired claim and a dead session never authorize deletion, and no command here deletes another session's folder.

At task close, check your own folders while you still hold the claim and before removing the worktree:

```sh
python3 scripts/task-worktree.py build-close --issue 42 --session <id>
python3 scripts/task-worktree.py build-close --issue 42 --session <id> --delete
```

The first command is a dry run. With `--delete`, a folder is removed only if every check passes:

- the same issue, session and worktree registered it, the claim is live, and the folder was not replaced since;
- it has Cargo's `CACHEDIR.TAG`, and every Cargo lock in it is held until removal finishes;
- it contains no Git metadata, special file, other filesystem, or symlink that leaves the folder;
- every file fits Cargo's layout, so a log, a test's leftovers in `target/tmp`, or a `package/` folder blocks removal;
- no other process has anything in it open, checked again after the folder is moved aside in its own parent directory.

Anything else is reported as `skipped` with the reason, left in place, and the command exits 1. Copy logs and shipped binaries out first with `--keep <file>`, relative to the folder. Each copy goes to the issue's evidence directory and is compared with the original before removal. Final binaries outside `debug/` block removal until each is named with `--keep` or you pass `--discard-binaries`.

The open-file check sees only processes your user may inspect. If a removal is interrupted, `build-list` shows the `remainder` path; inspect it and get the owner's decision rather than retrying. Never point these commands at folders under `~/.coven`.

### Review before releasing a claim

The proposed commands below are for isolated qualification until separately approved for rollout. Allocation warns about unresolved records without changing branch or worktree budgets. Use `python3 scripts/task-worktree.py build-report --limit 50` to review the registry. Pass the returned `next` value to `--cursor` with unchanged filters, or restart if observations change. Filter with `--issue` or `--session`. Unfiltered pages also show unknown targets without a Cargo marker. An absent leaf, an unavailable parent, a replaced folder and an interrupted removal require different decisions. Preserve every uncertain or existing orphan folder for its owner.

Run `python3 scripts/task-worktree.py build-preflight --issue 42` in the original claimed worktree after closing builds. Inspect every unresolved item and stop on failure. This check covers the issue and worktree across sessions. The proposed client checks the issue and current checkout again under the shared allocation lock during `coven claim release issue-42`. For a build registry or local target it requires Python 3 and uses the helper embedded in the client at compile time. A missing interpreter, unreadable registration, unapproved build or unknown local target stops release. Use this client and its matching helper together in disposable fixtures only.

Each new numeric issue claim has a unique generation, recorded under `task-claim-generations/` in the common Git directory. A live refresh retains it. A later acquisition invalidates unused handoffs, even for the same agent in the same second. Existing claims without generation metadata cannot approve historical work. Preserve legacy records and obtain a separate owner decision.

For an independently confirmed absent folder only, the registering agent with a live claim can approve a handoff. Use the original session and exact path and digest from a fresh report. Never create a registration or acquire a claim to authorize historical cleanup. A missing recorded folder identity or parent identity blocks reconciliation, including registrations made before Cargo created the folder and never refreshed by the owner.

```sh
set -- --issue 42 --session "$session" --path "$exact_path" --digest "$digest"
python3 scripts/task-worktree.py build-approve "$@"
```

After reviewing the dry run and obtaining explicit per-record permission, repeat with `--apply`. Run preflight again, verify the approved handoff, then release the original claim through the matching client. Verify the generation-named `.release` receipt under `task-builds/` covers every approved digest. A missing claim file alone never proves release. If claim removal succeeds but receipt publication fails, preserve all metadata for review and stop. Within one hour of approval, dry-run `python3 scripts/task-worktree.py build-reconcile "$@"`. Reconfirm storage and authority before repeating with `--apply`. Stop if any claim, takeover, overlap, remainder or replacement appears. Neither command removes a directory.

Inspect `build-report` and the matching digest-named approval and receipt under the common Git directory's `task-builds/`. A receipt records the original registration and its logical cleared state. The original JSON stays intact until a new registration. Only a published receipt counts after interruption. A partial file alone has no effect. If durability is uncertain, inspect the receipt before further action. Preserve expired decisions and unreadable journals for owner review. Never delete journals to retry. Prior helper versions ignore receipts and can show the original registration again. Keep all writers on a consistent reviewed version before rollout.

## Publish

After required verification, run `python3 scripts/task-worktree.py publish --issue 42 --expected-head <verified-sha> --expected-branch <verified-branch>` from the claimed task worktree. Publication uses the same common-Git lock as allocation and reads all live heads from origin's single effective push destination instead of cached tracking refs or a different fetch URL. Multiple push destinations are refused. It refuses main and detached HEAD. A new remote branch may be created only if it fits the 48-branch budget; an empty expected-SHA lease prevents replacing a branch created concurrently. Existing remote tasks may continue above the cap, but updates remain fast-forward-only. The push is bound to the exact selected HEAD and destination, and hosted CI/protected delivery remain separate gates.

If publication is necessary while the remote budget is full, use `--exception-issue <open-issue> --reason <reason>`. The helper verifies the tracking issue is open and records the branch, full SHA, live/projected counts and reason there before attempting the one push. Missing issue access, failed recording or a closed exception issue stops publication. This is an attributable one-publication exception, not a limit change, general bypass or release authorization. Follow up with the actual PR/push outcome and owned cleanup; a recorded request alone is not proof of publication.

The shared lock serializes cooperating sessions in this common Git directory. Independent clones and external Git clients are not atomically constrained by that local lock; they must follow the same procedure and reconcile live counts. GitHub PR state and Git ref deletion also lack a shared atomic transaction, so preservation and exact-ref leases remain mandatory at cleanup time.

## Inspect PR heads without storing refs

PR-head evidence is ephemeral. Read the SHA alone with `git ls-remote origin refs/pull/<n>/head`, or fetch one head with `git fetch origin refs/pull/<n>/head`, which records it only in `FETCH_HEAD`. Never fetch with a wildcard refspec into `refs/remotes/`, such as `+refs/pull/*/head:refs/remotes/pr/*`: one such evidence fetch left 1,209 untracked refs in this checkout.

To clear stray refs, list them with `git for-each-ref refs/remotes` and compare each against its live source. A ref whose exact SHA is still served by origin, for example at `refs/pull/<n>/head`, can be fetched again and needs no preservation. Preserve every other head in an owner-reviewed recovery bundle outside the checkout, with a ref-to-SHA manifest, and record the evidence on the owning issue. Then delete each ref with `git update-ref --no-deref -d <ref> <expected-sha>`, which refuses a changed ref. `--no-deref` matters for a leftover symbolic `refs/remotes/<namespace>/HEAD`: without it Git deletes the target and leaves a dangling symbolic ref that the inventory can no longer see. Delete such a `HEAD` first, then confirm `refs/remotes/<namespace>` is gone from the common Git directory. If the namespace belongs to a remote that should exist, configure that remote instead of deleting its refs.

## Prune after delivery and before new allocation

1. Refresh origin and the issue's PR/merge state through GitHub REST. Enumerate all local and remote branches and registered worktrees. Inspect shared claims and processes using the candidate path, including working directories, build outputs and logs. Preserve externally managed or detached review work unless its owner has explicitly released it.
2. Record each candidate's owner, issue, exact HEAD, path, PR disposition and acceptance evidence on its issue. Active claims, live processes, open PR heads, uncommitted changes, untracked or ignored files, unique commits and uncertain ownership block deletion. An expired claim, old commit or missing upstream is not a release.
3. Inspect `git -C <path> status --porcelain=v1 --untracked-files=all --ignored` and `git log origin/main..<branch>`. Check ignored data explicitly. Squash merging does not make the original commits ancestors of main; confirm the delivered tree and preserve an owner-reviewed recovery bundle outside the checkout before disposing of such a branch. A bundle preserves Git objects, not untracked, ignored or runtime files.
4. Stop only your own processes, preserve required receipts outside the worktree, clear your registered build folders with `build-close`, release your claim from that worktree, and recheck its exact HEAD and full status. If ownership or filesystem state changed, stop and reclassify. Never use `--force` to make removal succeed.
5. Remove the verified-safe worktree with `git worktree remove <path>`, then remove its local branch with `git branch -d <branch>`. If a squash merge prevents ancestry-based deletion, retain the branch until an authorized cleanup records its exact merged-PR head, merge ancestry, absence of open PR references, ownership release and verified recovery bundle on the owning issue. Recheck those conditions immediately before `git update-ref -d refs/heads/<branch> <expected-sha>`, which refuses a changed ref. This exception requires the complete evidence packet; do not silently substitute `-D` or delete a checked-out branch.
6. Delete the delivered remote branch only after rechecking the exact remote SHA and all open PR heads and bases. Use an expected-SHA lease, such as `git push --force-with-lease=refs/heads/<branch>:<expected-sha> origin :refs/heads/<branch>`. Preserve protected, stacked, held and uncertain refs. An open PR in a fork reusing the same name is not proof that origin's branch is its head.
7. Run `git worktree prune --dry-run` before removing stale registrations. Missing paths can be temporarily unavailable mounts; absence alone is insufficient deletion evidence. Remove a registration only after its owner/process/storage disposition is established. Finish with `git fetch origin --prune` and `python3 scripts/task-worktree.py check` and record the resulting counts and retained blockers.

The scheduled branch-triage action operates on remote delivery state, not local worktree ownership. Its MERGED classification requires the exact origin head to match the merged PR and that PR's merge commit to be in the fetched base. It refreshes all open PR heads and bases before deletion and uses an expected-SHA lease; stacked prerequisites, reused names, concurrent pushes and failed checks retain the ref. It must not be used as a local cleanup shortcut. Do not use missing-upstream force deletion, age-based deletion, automatic archival of active work or a global cleanup command to satisfy the budget. Pruning is complete only when eligible artifacts are removed, uncertain work is retained with an owner and next action, and the resulting counts are recorded.

## Verification

`python3 scripts/task-worktree-test.py` exercises allocation and publication against disposable Git repositories and real bare remotes, including stale tracking refs, stray remote refs, configured non-origin remotes, publication exceptions and non-fast-forward refusal. It also proves that build folders which fail any check stay untouched. `python3 scripts/branch-triage-test.py` runs remote triage against a disposable real Git remote and proves preservation through dry-run, remote deletion and eligible OPEN merge paths. Both run in the required Policy guard. Run the repository's applicable required guards before publishing allocator or lifecycle-policy changes. Passing these tests does not establish that a legacy worktree is safe to delete.
