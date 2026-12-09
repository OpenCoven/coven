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
`--work`. The routes then take about 25 minutes, most of it three real
five-minute waits for a signed authorization to expire.

## The record

`scripts/psyche-qualification.json` names the Psyche commit this Coven revision
is expected to work with, and three matched earlier pairs that individual
routes replay against:

| Pair | Used by |
| --- | --- |
| `digest` | `protected` and `protected-expiry`, as the pair from before protected steps |
| `events` | `events`, as the pair from before event pages |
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

   Psyche's scripts are taken from the recorded Psyche commit and Coven's from
   the Coven commit under test.
4. Prints one JSON report: both source revisions, every executable's SHA-256,
   the platform, and for each route its exit code, duration, observation count
   and every count or entry list the route printed. Those counts are read from
   the Psyche executable, not from Coven.

A route that exits 0 without printing an observation does not qualify.
`--only <route>` reruns one route and marks the report incomplete. `--logs
<directory>` keeps each route's output.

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
- `mission`: an owner-submitted retention mission. It is refused until the
  daemon advertises the envelope (`COVEN_EXPERIMENTAL_RETENTION_MISSIONS=1`).
  Then there is one occurrence, one attempt and one host entry, read back
  through `coven.automations.psyche.inspectMissionAttempt.v1` by its owner
  only.

## What CI runs

CI runs `scripts/qualify-psyche-test.py`, which covers the driver with
disposable repositories and a stand-in `cargo`. CI does not build Psyche or run
the routes.

## What it does not cover

- Routes that are not on `main` yet.
- Session-launch contracts with no installed Psyche counterpart.
- Linux has not been run. The fixtures are Unix-only and are expected to work
  there unchanged.
