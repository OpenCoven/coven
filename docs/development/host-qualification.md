# Qualifying an installed Coven against Coven Host

Coven builds [coven-host](https://github.com/OpenCoven/coven-host) in at one
pinned commit, named in `crates/coven-cli/Cargo.toml` and resolved in
`Cargo.lock`. coven-host ships four journeys that drive an installed `coven`
binary through real Castle work on disposable state. One command runs them at
the pinned commit:

```sh
python3 scripts/qualify-host-castles.py --coven "$(command -v coven)" \
    --coven-revision <40-hex commit the binary was built from>
```

It needs Python 3.9 or later, Git, and network access to fetch coven-host
unless `--host-source <clone>` names a local clone. It writes only inside a
temporary directory, and it removes `COVEN_HOME` and `COVEN_HOST_STATE` from
the journeys' environment so they cannot touch a real profile.

## What it checks

1. The manifest and the lockfile name the same full coven-host commit. A tag,
   a branch, a short SHA or a disagreement is refused.
2. With `--coven-revision`, the pin is read at that Coven commit, not from the
   working tree, and the binary must embed that commit. This is the form to use
   for a released package: pass the commit the release was built from.
3. The journeys are taken from coven-host at exactly the pinned commit:
   `test_named_castles.py`, `installed_profile_recovery.py`,
   `installed_deletion.py` and `test_multi_client.py`.
4. The driver checks the supplied wrapper or executable with `--version`, then runs each journey directly against the resolved native executable so peer shutdown targets the server PID. The driver resolves relative paths before changing directories and asks the npm wrapper for its platform binary with `--print-native-binary-path`. This also covers hoisted packages. For the bundled `packages/cli` wrapper, the driver checks the wrapper source before selecting its native executable using Node’s platform and architecture.

The driver keeps Python assertions enabled even if the caller sets `PYTHONOPTIMIZE`. Each Unix journey runs in its own process group. On timeout the driver kills that group, reaps its leader and uses `daemon stop` for disposable profiles with remaining daemon state before starting another journey. A cleanup refusal stops qualification.

## Output

One JSON report on standard output: the Coven revision when given, the
coven-host revision, the binary's version and SHA-256, the platform, and
for each journey its exit code, duration, the `PASS` lines it printed and the
last line of its error output when it failed.

| Exit | Meaning |
| --- | --- |
| 0 | Every journey passed. |
| 1 | At least one journey failed or timed out. The report says which. |
| 2 | The qualification could not start. The report has a `refused` reason. |

## When to run it

- Before changing the coven-host pin, against a build of the new pin.
- After a release, against the package installed from the public registry, on
  each platform the release supports.

Record the report with the change or on the release's issue. CI does not run
the journeys: they need an installed binary and take several minutes. CI runs
`scripts/qualify-host-castles-test.py`, which covers the script itself.

## What it does not cover

- Windows. The journeys are Unix-only today.
- Two machines over SSH. The journeys run both ends on one machine.
- Cases outside the four journeys, such as an older daemon or a daemon killed
  mid-transfer.
