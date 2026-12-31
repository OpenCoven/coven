---
title: "Local verification contract"
summary: "Repository-owned verification tiers, failure semantics, and CI coverage."
source_adjacent_reason: "Defines scripts/dev-verify.sh behavior and its mapping to the checked-in CI workflow."
---

# Local verification contract

Run from any directory; the script resolves its own worktree:

```bash
bash scripts/dev-verify.sh --quick
bash scripts/dev-verify.sh --pr --range origin/main...HEAD
bash scripts/dev-verify.sh --full
bash scripts/dev-verify.sh --pr --plan
```

Select exactly one tier. `--plan` prints command arguments, working directories,
prerequisite names, time limits, and skips; it does not execute checks or report a pass.
The default committed range is `origin/main...HEAD`. Fetch the appropriate base
yourself before running; this tool never fetches or rewrites the checkout.
Both range endpoints are resolved to commit SHAs at startup and printed. The
same immutable range drives routing and later guards even if another worktree
fetches a new base. Do not edit the checkout during execution: working-file,
compiler and package checks inspect live contents, not an atomic snapshot.
An invalid or unavailable range fails before check execution. In shallow
checkouts, fetch the base/history rather than substituting a narrower range.

| Check | Quick | PR | Full |
| --- | --- | --- | --- |
| Rust compiler and Cargo match `rust-toolchain.toml` | Yes | Yes | Yes |
| Formatting and `cargo check --workspace --locked` | Yes | Yes | Yes |
| Secret scan of tracked working files and history | Yes | Yes | Yes |
| Privacy: committed range, staged index, changed working files | Yes | Yes | Yes |
| Documentation ownership of changed working files | Yes | Yes | Yes |
| Node matches `.node-version` | No | Yes | Yes |
| Documentation ownership of committed range | No | Yes | Yes |
| Clippy with `-D warnings`; locked workspace tests | No | Yes | Yes |
| Entire Policy guard command inventory and drift check | No | Yes | Yes |
| `cargo deny --all-features check advisories licenses bans sources` | No | Yes | Yes |
| Channels and OpenClaw install/build/test | No | CI path classification | Both |
| Optional browser readiness (no download) | No | Declared packages only | Declared packages only |
| Exact-checkout native Automations audit | No | CI-only | Before other checks |
| Threads clock and daemon feature suites | No | CI-only | Yes |
| AFS mount feature lint/tests | No | CI-only | Linux/macOS |
| Restricted-runtime lint/tests | No | CI-only | macOS |

The PR tier deliberately runs the core Rust and policy checks even for paths
whose CI routing is narrower. Package routing reuses
`scripts/classify-ci-changes.py` over the union of committed-range, staged,
unstaged, and untracked non-ignored paths. Package installs use `npm ci` for
Channels and `pnpm install --frozen-lockfile --ignore-scripts` for OpenClaw.
The latter requires the exact `packageManager` pin in its package manifest.
There is no root npm package. Build and test commands run inside their package.

The existing secret scanner inspects tracked working contents and committed
history; it does not independently scan index contents or untracked files.
Stage new files and commit the intended changes, then verify the exact committed
checkout before publication. Working-file privacy coverage does not substitute
for this secret-scan boundary. CI and the local audit both pass `--all-features` explicitly. The Linux job verifies the pinned cargo-deny release archive against its SHA-256 before extracting the executable.

## Prerequisites and effects

Provision tools and native link libraries before verification. The runner
does not install system packages, elevate privileges, activate a global package
manager, or change toolchain pins. A tool with the wrong version fails its pin
check even when it was installed outside rustup. Missing `cargo-deny`, pnpm,
compilers, libraries, or network access are real failures, not successful skips.
CI provisions these separately; use its reviewed setup and repository bootstrap
contract when available.

Package installs and tests can create normal build outputs. The actionlint
guard downloads its existing checksum-verified pinned artifact; dependency
audit and package installs may require network access. Verification makes no
claim of offline operation. Keep build caches outside the checkout when using
the exact-checkout native audit, for example:

```bash
CARGO_TARGET_DIR=/tmp/coven-task-target bash scripts/dev-verify.sh --full
```

The native audit requires a clean committed checkout, including ignored files,
and retains evidence in a newly allocated external temporary directory printed
before execution. It runs before package installs and other tests. Clean up
your task's artifacts after inspecting them; the runner retains audit evidence.

## Output and exit contract

Each executed check prints `RUN` with shell-quoted arguments, streams its child
stdout/stderr, then prints `PASS` or `FAIL` with the child status. Arguments are
passed directly without shell evaluation. Independent checks continue after a
failure. Dependent checks print `SKIP` naming the failed prerequisite; that skip
does not turn the run green. Planned commands print `PLAN`, never `PASS`.

Exit 0 means all selected local checks passed, or a requested plan was printed.
A real run returns its first failing child status; child signals use `128 +
signal`. Usage, invalid inventory, and pin validation errors return 2; a missing
executable returns 127 and another execution error returns 126. Interruption
returns 130. The summary explicitly retains unverified CI-only checks.

Every check has a time limit: 4 hours for `cargo test` checks and 1 hour for
the rest. These are hang guards, not performance budgets. A check still running
at its limit prints `TIMEOUT`, has its process tree killed, and ends as
`FAIL <name> (exit 124)`; independent checks then continue.

On macOS and Linux each check runs in its own session, without a controlling
terminal. The kill covers the check's process group and every descendant still
linked to it by parentage, including one that started its own session. A
process that had already detached from its parent in a separate session cannot
be attributed to the check and is not killed. Interrupting the runner, or
sending it SIGTERM or SIGHUP, kills the running check the same way and returns
130 or `128 + signal`. A signal the caller already ignores stays ignored, so a
run under `nohup` survives its terminal.

Missing applicable tools never become not-applicable. Non-selected packages,
out-of-tier checks, and unsupported host feature suites have explicit skip
reasons. PR/full runs `node scripts/browser-capability.mjs --check` after
package checks. With no declared browser tests this reports `not-applicable`;
otherwise a lock-matched installed package and a working browser are required.
The runner never downloads browsers. Use the optional `--install` command during
setup and keep `PLAYWRIGHT_BROWSERS_PATH` consistent; see
[optional browser verification](../../scripts/browser/README.md). The smoke
checks one selected browser, not the package's whole browser test suite.
Policy guard installs the locked parser tools and runs browser contract tests;
it does not download or launch browser artifacts.

The fresh Debian/Ubuntu bootstrap matrix is a routed required CI job; run its
explicit [safe container runner](../../scripts/bootstrap-contract/README.md)
locally when Docker is available. PR/full includes its host contract tests and
the A2 Cloud fixture suites, not actual container execution. These fixture
suites require maintained Python 3.11+ as documented by the Cloud setup scripts.

## CI remains final merge authority

The following are explicitly reported as CI-only; local tier success does not
prove their results:

- The full tier covers only its host. CI also runs Linux workspace and Threads jobs, macOS feature jobs, Windows workspace, relay and Threads jobs, and the post-merge macOS suites.
- On Rust pushes to main, the two macOS workspace shards exclude `coven-relay`. The Threads job runs the full relay package once without the Threads clock feature, even if a Threads step fails. The gate requires both workspace shards and the combined Threads and relay job to succeed.
- The Windows Rust jobs do not run on a pull request. They first run when the
  merge queue builds the entry, so a green pull request does not prove Windows.
  A Windows failure removes the entry from the queue; fix it and requeue.
- Required exact-commit Automations protocol and authority bundle generation,
  digest verification, and artifact upload. Their unit tests are in Policy guard;
  unit tests do not prove artifact delivery.
- Release-target npm onboarding matrix and the pinned engine contract job.
  A pull request that changes packaging smokes the Linux package only. The
  Windows and Intel macOS rows first run when the merge queue builds the entry,
  and the Apple Silicon row first runs on `main`.
- Informational/post-merge performance collection and the real mount probe.
- Fresh Debian/Ubuntu bootstrap execution on routed setup, dependency and workflow changes.
- GitHub's required `PR gate`, merge-queue evaluation, and protected-main review.

Record exact failed commands and environment differences in the issue/PR.
Do not equate a macOS run with Linux or Windows CI, container results with a
managed Cloud VM, or a plan/fixture run with actual Rust/package execution.

### Observed environment-only differences

A representative macOS `--pr` run against the hosted queue run of the same
tree matched every shared check once the host met CI's pins. The failures seen
before that were caused by the host, not the code, and each still fails the
local run instead of skipping:

| Host condition | Local symptom | CI equivalent |
| --- | --- | --- |
| `python3` resolves to Python older than 3.11 (for example Xcode's 3.9) | `scripts/cloud/*-test.py` fail with `No module named 'tomllib'` or the tarfile security-filter `ProvisionError` | `actions/setup-python` provides current 3.x |
| `cargo-deny` not installed | `dependency-audit` fails: `no such command: deny` | CI verifies and runs the pinned Linux release |
| pnpm differs from the `packageManager` pin | `pnpm-pin` fails; OpenClaw install/build/test and browser readiness `SKIP` on that prerequisite | the OpenClaw job installs the pinned pnpm |
| Heavily loaded shared host | daemon smoke tests can exceed the per-request `lifecycle-health` budget | dedicated runners; never widen the budget to compensate |

Provision the tools without changing the repository pins, for example by putting
a supported `python3`, the pinned pnpm, and `cargo install --locked
--root <dir> cargo-deny` first on `PATH` for the run. When a load-sensitive
failure does not reproduce on an idle rerun, record both runs. Do not retry
until green without recording them.

## Diagnosing concurrent setup integration failures

Build `cargo test -p coven-cli --test setup_cli --locked --no-run` before launching concurrent copies of the resulting test binary. Record the source revision and working diff, binary hash, host, round/process counts, controlling-terminal context, command, exit status and separate complete output for each process. Keep the first failure and subsequent attempts; sequential or filtered passes do not establish concurrent full-binary acceptance.

On macOS, signaling an all-zombie process group can return `EPERM`. Setup cleanup uses its existing 250 ms grace period to reap the child and observe the group disappear rather than immediately rejecting the completed action. A group that remains inaccessible at escalation retains the permission failure. The native regression uses `waitid(..., WNOWAIT)` to hold this state deterministically without a scheduling delay.

The descendant-timeout fixture waits for its provider to announce a descendant PID before starting the unchanged 250 ms action budget. Early provider exit is an explicit readiness failure, and the readiness wait has a separate 30 s hang guard. This keeps host scheduling delay from erasing the descendant whose cleanup the test must prove.

The inherited-terminal and Copilot fixture parents include captured helper stdout/stderr in a failed status assertion. The verification helper already includes both streams. In test builds, version-probe diagnostics distinguish `Ok(None)` from an I/O error kind and OS code without printing provider output or private paths. `Ok(None)` alone does not identify a timeout: it can also mean unsuccessful provider exit or rejected version text. Production report redaction, outcome mapping and deadlines remain unchanged.

Compare full-binary stress with a shared controlling terminal against separate sessions before attributing a failure to terminal contention. The interactive login regression creates a real PTY, so a consent timeout alone is insufficient evidence of interference with the stress driver's terminal. Preserve its transcript and inspect the actual process/session/foreground groups. Do not widen production deadlines or skip tests to make the stress run pass.

## Keeping the inventory current

`scripts/dev-verify-policy.json` explicitly lists the Policy guard's single-line
commands. The runner separately supplies the committed-range docs/privacy
commands and working/index checks. Its source digest covers the entire policy
job, including multiline range handling. A changed command list or policy job
fails closed before PR/full execution. Review every CI change, update the mapped
commands and this table, then update the digest only after accounting for every
step. Never update the digest alone to dismiss a new required guard.

CI runs `python3 scripts/dev-verify-test.py` in Policy guard. Its subprocess and
disposable-repository tests cover orchestration, failure propagation, argument
handling, routing, range validation, and inventory drift. They do not substitute
for real tier runs. Preserve canonical standalone commands and CI jobs rather
than replacing CI with this wrapper.

## Qualifying an installed Claude Code version on macOS

Run this opt-in check for each Claude Code version proposed for [scoped writes](../API-CONTRACT.md#claude-scoped-writes-v1). Use a clean macOS checkout inside your home folder and outside the per-user temporary directory, with the native sandbox available and Claude Code 2.1.318 or later on PATH. Use the repository Rust toolchain. No provider account, relay binary or API key is needed.

```bash
(
  set -euo pipefail
  scratch=$(mktemp -d)
  trap 'rm -rf "$scratch"' EXIT
  export COVEN_HOME="$scratch"
  unset COVEN_HARNESS_ADAPTER_MANIFEST COVEN_HARNESS_ADAPTER_DIRS COVEN_CLAUDE_BYPASS_PERMISSIONS
  cargo test --locked -p coven-cli --lib installed_claude_scoped -- --ignored --nocapture | tee "$scratch/result"
  if ! grep -Fq 'test result: ok. 2 passed; 0 failed;' "$scratch/result"; then
    echo 'Expected two passing installed Claude tests. Check the target and filter.' >&2
    exit 1
  fi
)
```

Record the commit, printed Claude version and two passing tests. Zero tests, including on other platforms, means no qualification. Run it from a normal terminal, not from inside a Claude session. Each test gives Claude a disposable home, a dummy key and a scripted model on loopback. The write test checks the tool results returned to the model and the files left on disk. Both the primary root and writable child must accept writes. In the separate read-only leaf and the read-only parent, Read must succeed, Write and Edit must report permission refusals, and Bash redirection must fail without creating a file.

The read test grants a repository and a read-only folder, and leaves the repository's sibling worktree ungranted. Shell reads of the granted folders must succeed. Reads of the sibling must fail through an absolute path, a relative path, a link, a script and a child process, and so must running or listing it. The Read tool must report a permission refusal, and the sibling's content must never reach the model.

A missing executable, unsupported version, unavailable sandbox, timeout, missing tool result or incomplete stream is a failed qualification. Check the installed binary, native sandbox and loopback availability before retrying. If a file changes unexpectedly, preserve the failure and withhold qualification. Keep the launch policy intact. This check covers the installed CLI with a synthetic model. Packaged desktop qualification remains separate.

## Measuring concurrent harness launches

Use the same pinned release toolchain, short temporary directory and script for both binaries on macOS or Linux. Save each report separately. The harness is a local fixture. Warm both builds, alternate them in both orders and keep failed attempts.

```bash
TMPDIR=/tmp node scripts/benchmark-chaos.mjs --binary /path/to/coven --concurrency 1,8,32 --output /tmp/coven-launch-trial.json
```

Compare `launchToResponse` with `launchToFirstMeaningfulOutput`. The response includes validation, durable admission and runtime attachment. The remaining `responseToFirstMeaningfulOutput` includes polling and event retrieval. Each delay comes from the same session. Subtracting aggregate percentiles gives misleading results. A faster daemon response alone cannot establish a faster first visible answer.

Require all sessions to produce output and reach terminal states after cancellation. Inspect event writer queues and drops, memory, disk growth and cancellation time in each report. Aim to halve median first output at 32 clients relative to the #2139 baseline. Investigate repeatable tail or single-client regressions. For slow response times separate store opening, writer wait and process creation. On macOS check the file limit inherited by the launched daemon. For slow event retrieval measure page reads alongside output persistence and verify event order across restart.

## Measuring session lists and the dashboard overview

Build both revisions with the pinned toolchain using `cargo build --release --locked -p coven-cli --bin coven`. Keep each binary separately and use the same benchmark script for both. On macOS or Linux, run the following from the checkout containing the script, substituting the path to each binary.

```bash
node scripts/benchmark-cli.mjs --binary /path/to/coven --iterations 30 --session-counts 1000,10000 --event-counts none --output /tmp/coven-session-trial.json
```

Choose a fresh output path for each run. Alternate revisions in both orders on the same host. The `sessions_N` scenario reads a bounded first page. The `overview_N` scenario uses the same N open sessions and checks the count after each timed response. Both exclude seeding. Report registration errors separately and retain failed runs. Check the raw samples for outliers before comparing median and p95.

For a memory check, sample the fixture daemon’s resident size after seeding and during repeated overview requests. With no familiar IDs, the overview should retain no collection proportional to the session count. Investigate a sustained rise across repeated reads or a repeatable p95 regression. Compare like datasets and report the OS, load and sampling interval. Resident memory includes allocator and SQLite caches, so a single high sample cannot establish a leak.

## Measuring concurrent external registration

On macOS or Linux, save the pinned release binaries and their commit IDs as above. Run from the checkout containing the benchmark. Choose a new output file for each run. A short temporary path leaves room for the Unix socket name.

```bash
TMPDIR=/tmp node scripts/benchmark-registration.mjs /path/to/coven 32 > trial.jsonl
TMPDIR=/tmp node scripts/benchmark-registration.mjs /path/to/coven 1,2,4,8,16,32,64 > sweep.jsonl
```

Each level starts a disposable daemon and submits 1,000 distinct external sessions under one project root. A worker starts another request as soon as one completes. Timing excludes startup, the live list, a same-ID retry and the restart check. JSON lines include every attempt, elapsed time, successful requests per second and latency percentiles. Require a zero exit status as well as 1,000 successes. The runner checks exact IDs before and after restart and leaves failed homes for inspection. Keep those homes private.

Warm up both builds, then alternate baseline, candidate, candidate, baseline. Reverse the order and repeat under compilation load. Require zero unexpected failures, lost acknowledgements or extra sessions. At 32 clients, aim for twice the original throughput, half the p95 and 30% of the original p99 against the pre-coordination baseline from #2139. Investigate repeatable single-client regressions outside run-to-run variation. Keep adverse trials and compare equivalent counts on the same machine.

For database lock errors near five seconds, measure connection setup, queue wait, the immediate transaction wait, reservation validation and commit separately. Check the persisted IDs before retrying. For disconnects at 64 clients, check handler turnover separately from SQLite. An observer polling health alongside 64 concurrent Stop requests can arrive before any handler returns. The listener holds at most one waiting socket and shares one second of waiting across the entire backlog, checking for shutdown every 25 ms. A returned slot allows service but does not renew the budget until the listener drains the backlog. After a timeout the listener rejects excess requests immediately until a handler returns. A validated shutdown request deducts admission waiting from its cleanup budget. Check Stop and health under mixed load before drawing conclusions about interactive latency.
