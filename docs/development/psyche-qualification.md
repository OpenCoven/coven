# Qualifying Coven against Psyche

Coven and [Psyche](https://github.com/OpenCoven/psyche) are separate programs.
Coven's unit tests exercise the bridge against stand-ins. The installed
qualification runs real binaries of both, built from named commits, on
disposable state. One command runs every delivered route:

```sh
python3 scripts/qualify-psyche.py --work "$HOME/.cache/coven-psyche-qualification"
```

It needs Python 3.9 or later, Git, the Rust toolchains both repositories pin,
and network access to fetch Psyche unless `--psyche-source <clone>` names a
local clone. A first run makes eight builds and needs about 16 GB under
`--work`. The routes then take about 30 minutes, most of it three real
five-minute waits for a signed authorization to expire.

## The record

`scripts/psyche-qualification.json` names the Psyche commit this Coven revision
is expected to work with, and three matched earlier pairs that individual
routes replay against:

| Pair | Used by |
| --- | --- |
| `digest` | `protected` and `protected-expiry`, as the pair from before protected steps |
| `events` | `events`; the earlier issuer must refuse the current store, while the earlier Psyche host must negotiate event pages under the current issuer |
| `protected` | the seven `protected-close-*` routes, as readers of the first protected profile |

Every revision is a full commit. Update the record in the same change that
makes Coven depend on a newer Psyche, run the command and record its report
with the change.

## What it does

1. Refuses a checkout with uncommitted changes, so the report describes a
   commit.
2. Builds Coven at `HEAD` and each recorded revision in its own detached clone
   under `--work`, with `cargo build --locked`. A finished build is reused only
   while its clone is still clean at the same commit. A clone that has moved or
   been edited is refused.
3. Runs each route against those executables:

   | Route | Script |
   | --- | --- |
   | `digest` | Psyche `qualify_installed.py` |
   | `events` | Coven `scripts/qualify-psyche-events.py` |
   | `pair`, `pair-lost-ack` | Psyche `qualify_pair.py` |
   | `protected`, `protected-expiry` | Psyche `qualify_protected.py` |
   | `protected-close-*` (seven cases) | Psyche `qualify_protected_close.py` |
   | `retention-operation`, `retention-mission` | Coven `scripts/qualify-psyche-retention.py` |
   | `mismatch-digest`, `mismatch-unpinned`, `mismatch-newer-host` | Coven `scripts/qualify-psyche-mismatch.py` |
   | `outcome-match`, `outcome-mismatch`, `outcome-lost-ack` | Psyche `qualify_outcome.py` |
   | `checker-match`, `checker-mismatch` | Coven `scripts/qualify-psyche-checker.py` |
   | `stop-before`, `stop-between`, `stop-race` | Psyche `qualify_stop.py` |
   | `timeout-timeout`, `timeout-ambiguous` | Psyche `qualify_timeout.py` |
   | `role-pair`, `role-before`, `role-between`, `role-race` | Psyche `qualify_role.py` |
   | `role-interrupt-before`, `role-interrupt-control`, `role-interrupt-lost-ack` | Psyche `qualify_role_interrupt.py` |

   Psyche's scripts are taken from the recorded Psyche commit and Coven's from
   the Coven commit under test.
4. Prints one JSON report: both source revisions, every executable's SHA-256,
   the platform, and for each route its exit code, duration, observation count
   and every count or entry list the route printed. Those counts are read from
   the Psyche executable, not from Coven.

A route that exits 0 without printing an observation does not qualify.
`--only <route>` reruns one route and marks the report incomplete. `--logs
<directory>` keeps each route's output.

The recorded Psyche tree also contains `qualify_project_mismatch.py`, but the driver does not run it until the recorded Coven producer advertises `projectsV1`. That profile first enrolls its disposable checkout through `coven project create`; on a producer without Projects it deliberately skips enrollment, so replacing the unenrolled path cannot be a valid `ProjectMismatch` control.

| Exit | Meaning |
| --- | --- |
| 0 | Every route passed. |
| 1 | At least one route failed, was silent or timed out. |
| 2 | The qualification could not start. The report has a `refused` reason. |

## The retention routes

`scripts/qualify-psyche-retention.py` can also be run on its own against two
binaries you already have:

```sh
python3 scripts/qualify-psyche-retention.py \
    --profile "$PSYCHE_SRC/profiles/authenticated-automation/qualify_installed.py" \
    --coven "$COVEN" --psyche "$PSYCHE"
```

- `operation`: `retention-report.1` through the ordinary dispatch route. It is
  refused, with nothing reserved, until the installed Psyche sets
  `allowRetentionReport`. Then there is one host entry, and the same result and
  receipt after a daemon restart and after the opt-in is withdrawn.
- The `mission` journey submits a retention mission as the owner. The daemon refuses it until it advertises the envelope (`COVEN_EXPERIMENTAL_RETENTION_MISSIONS=1`). Once enabled, the mission has one occurrence, one attempt and one host entry. Only the owner can read that attempt through `coven.automations.psyche.inspectMissionAttempt.v1`. When the retained receipt matches Psyche’s result but Psyche has yet to verify it, inspection returns HTTP 422 `ILLEGAL_TRANSITION`. The test repeats the refusal after restart, verifies the receipt explicitly and confirms the same verified report across another restart. Inspection never delivers the receipt or repeats the dispatch. A wrong owner or attempt receives HTTP 404 in both states.

## The mismatch routes

Coven starts only the Psyche executable that
`$COVEN_HOME/psyche-bridge/integration.json` names, and only while its SHA-256
matches the pinned one. `scripts/qualify-psyche-mismatch.py` breaks that
agreement three ways and checks what the owner is told. It can also be run on
its own, with the same arguments as the retention script:

| Route | The installation |
| --- | --- |
| `mismatch-digest` | The pinned digest differs from the executable. |
| `mismatch-unpinned` | `integration.json` is missing. |
| `mismatch-newer-host` | The pinned executable advertises only a later profile major. This is a stand-in script, because no Psyche does yet. |

Each route runs twice on fresh state:

- Before anything is dispatched, the dispatch is refused with 422
  `CAPABILITY_UNSUPPORTED`. Lookup then answers 404 `NOT_FOUND`, there is no
  host entry, and the same adoption key dispatches once the pin is repaired.
- After a dispatch, `events`, a dispatch replay and `settle` are each refused
  with a coded error. Lookup still returns the retained attempt unchanged.
  Once the pin is repaired, the event stream continues, the replay returns the
  original result and `settle` issues the receipt, still with one host entry.

The second half checks that each refusal carries an error code, not which
code. Today `events` answers 500 `INTERNAL` there, and the first-dispatch
message names an unsupported profile even when the cause is the pin. Both are
recorded on [#1928](https://github.com/OpenCoven/coven/issues/1928). The
route prints every code and message, so `--logs` shows what an owner saw.

A Psyche that is too old for event pages is covered by the `events` route, which runs that earlier Psyche host under the current issuer and expects 422 `CAPABILITY_UNSUPPORTED`. The recorded earlier issuer is also executed against the stopped current-generation store, where it must fail with the exact `unsupported ward_audit schema fingerprint` refusal. The route never asks that issuer to reopen a store initialized by a newer issuer.

## Reopen a retained checker attempt

The `checker-match` and `checker-mismatch` routes run `scripts/qualify-psyche-checker.py` against the exact pair pinned by the general qualification record. Both deliberately lose the dispatch acknowledgement before reopening the retained attempt. The standalone command remains useful for focused diagnosis.

```sh
for expectation in match mismatch; do
  python3 -B scripts/qualify-psyche-checker.py \
    --profile "$PSYCHE_SOURCE/profiles/authenticated-automation" \
    --coven "$BIN/coven" --psyche "$BIN/psyche" \
    --digest "$BIN/psyche-digest-worker" --verifier "$BIN/psyche-verifier-worker" \
    --expectation "$expectation" --lose-dispatch-ack || exit 1
done
```

The runner creates a disposable project and home. It reads the accepted definition, owner grant and exact input before dispatch, compares them with the producer's immutable registration, and independently checks the Psyche reservation, terminal and both workers. The two predecessor checks run first. The original pair contributes one entry per worker. The outcome check adds one more. Restart, incomplete restore, repeated delivery and a paused definition must leave those counts unchanged.

A verified receipt can report a failed check. `checker-history` identifies the terminal verdict, execution, receipt and commitments to the complete packet, terminal, audience and principal, familiar, worker enrollment, artifact and expected digest. These are historical comparisons for OpenCoven/psyche#172. They convey no dispatch authority. An agreement revision, observation boundaries, target revision, dependency vector, freshness policy and current authorization must be independently available before evaluating a maintained outcome. Missing context leaves that assessment unavailable.

For an inconsistent restore, preserve the original producer database, both host ledgers, configuration and historical key evidence together. Reopen a complete matching backup with fresh admission disabled. Never reconstruct missing approvals or register an expectation from the reported result. This change adds no table, route or wire field. Rolling back the producer removes the added correlation checks, so suspend any dependent assessment before rollback.

## What CI runs

CI runs `scripts/qualify-psyche-test.py`, which covers the driver with
disposable repositories and a stand-in `cargo`. CI does not build Psyche or run
the routes.

## What it does not cover

- Routes that are not on `main` yet.
- Session-launch contracts with no installed Psyche counterpart.
- Linux has not been run. The fixtures are Unix-only and are expected to work
  there unchanged.
