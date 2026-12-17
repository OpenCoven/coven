---
summary: "Name a Mac on your tailnet for a familiar's computer tool: set, show and clear its remote screen."
read_when:
  - Letting a familiar work on another Mac's apps
  - Looking up coven familiar screen
  - A familiar's Coven Code runs can or cannot see a remote screen
title: "coven familiar screen"
description: "Reference for coven familiar screen set, show and clear: the per-familiar remote screen setting, where its parts are kept, the Tailscale route check, and which engine launches receive it."
source_adjacent_reason: "Tracks the familiar screen commands and the engine launch environment implemented in crates/coven-cli/src/remote_screen.rs and pty_runner.rs."
---

`coven familiar screen` names one Mac on your tailnet that a familiar's
`computer` tool works on. Coven Code drives that Mac over Screen Sharing (VNC),
signing in with an Apple Remote Desktop account. The setting is per familiar
and off by default; a familiar without one keeps the local behavior.

```sh
coven familiar screen set sage --url vnc://studio-mac.example.ts.net --user owner
coven familiar screen show sage
coven familiar screen clear sage
```

`coven familiars screen …` is the same command. To show the Ward surface of a
familiar whose id is `screen`, run `coven familiars -- screen`.

> Naming a screen is a grant. Coven Code runs for that familiar, including
> Chat turns and other runs that cannot ask you, can then see and control
> that Mac without asking before each action. A `deny` rule for `computer`
> still wins. See the [safety model](../daemon/safety-model.md#remote-screens).

The variables do nothing until the installed Coven Code includes the remote
screen backend (OpenCoven/coven-code#648). Older engines ignore them.

## set

```sh
coven familiar screen set <familiar> --url vnc://<host>[:<port>] --user <account> [--password-stdin]
```

| Option | Notes |
| --- | --- |
| `<familiar>` | Must be in `familiars.toml`. An unknown id is refused. |
| `--url` | `vnc://host` or `vnc://host:port`; the port defaults to 5900. No user name, password, path, query or fragment. These are the same rules the engine applies. |
| `--user` | The Mac account to sign in as. Trimmed; must be one line. |
| `--password-stdin` | Read the password from stdin instead of asking. One trailing line break is dropped. |

Without `--password-stdin`, `set` asks for the password twice on the terminal
and does not echo it. With no terminal, it stops and asks for
`--password-stdin`. The password is never accepted as an argument:

```sh
printf '%s' "$MAC_PASSWORD" | coven familiar screen set sage \
  --url vnc://100.101.102.103 --user owner --password-stdin
```

`set` checks the address, the account and the familiar before asking for the
password. It then saves the address and account in
`<COVEN_HOME>/remote-screens.toml` and stores the password in the OS keychain.
If the file can't be written, the keychain is not touched; if the keychain
refuses, the file is put back as it was. Either way nothing changes, so a
failure never leaves a password that no screen names. Setting a different
account for the same familiar removes the old account's keychain item. After saving,
`set` looks the host up once and warns on stderr when it does not resolve
only to Tailscale addresses. It never connects.

## show

```sh
coven familiar screen show <familiar> [--json]
```

Prints the address, the account, the keychain service, and whether the
keychain holds a password. The password itself is never printed. It also
looks the host up once and reports whether every address it resolves to is a
Tailscale address (`100.64.0.0/10` or `fd7a:115c:a1e0::/48`). It never
connects to the Mac.

```text
Remote screen for sage
  url               vnc://studio-mac.example.ts.net
  user              owner
  keychain service  ai.opencoven.coven.remote-screen.sage
  password          stored in the keychain
  route             on your tailnet (studio-mac.example.ts.net resolves only to Tailscale addresses: 100.101.102.103)

Coven only looked up the name; it did not connect to the Mac.
```

With `--json`:

```json
{
  "familiar": "sage",
  "configured": true,
  "url": "vnc://studio-mac.example.ts.net",
  "user": "owner",
  "keychainService": "ai.opencoven.coven.remote-screen.sage",
  "passwordStored": true,
  "valid": true,
  "route": { "status": "tailnet", "tailnet": true, "addresses": ["100.101.102.103"] }
}
```

`passwordStored` is `null` when the keychain could not be checked, for example
while it is locked. `route.status` is `tailnet`, `off-tailnet` (only the
addresses outside the ranges are listed), `unresolved` or `timed-out`. A
familiar without a screen prints `{"familiar": "sage", "configured": false}`.

## clear

```sh
coven familiar screen clear <familiar>
```

Removes the entry, then the keychain item. If the file can't be written, or
the keychain refuses and the entry is put back, nothing changes, so a failure
never leaves a screen that engines are given without its password. A familiar with no screen is reported and nothing changes.
`clear` also works for a familiar that is no longer in `familiars.toml`.

## Where the parts are kept

| Part | Where |
| --- | --- |
| Address and account | `<COVEN_HOME>/remote-screens.toml`, owner-only (`0600` on Unix) |
| Password | The OS keychain item with service `ai.opencoven.coven.remote-screen.<familiar>` and the Mac account as its account |

```toml
# Remote screens for familiars, written by `coven familiar screen`.
# Each password is in the OS keychain, never in this file.

version = 1

[familiars.sage]
url = "vnc://studio-mac.example.ts.net"
user = "owner"
```

The file is written under `remote-screens.toml.lock`, staged in a hidden
sibling and renamed into place. A file that does not parse, or has another
`version`, is refused and left as it is.

Coven and the engine use the same keychain backends: the macOS Keychain,
Windows Credential Manager, and the Linux kernel keyring. Items in the Linux
kernel keyring do not survive a reboot or the end of the login session; run
`set` again after one. On macOS, the first time Coven Code reads the item,
macOS may ask whether `coven-code` may use it. Choose **Always Allow**, or
runs that cannot ask you will fail to sign in.

## Which launches receive it

Coven sets three variables for the engine (`coven-code`) only:

| Variable | Value |
| --- | --- |
| `COVEN_REMOTE_SCREEN_URL` | The saved `vnc://` address |
| `COVEN_REMOTE_SCREEN_USER` | The saved account |
| `COVEN_REMOTE_SCREEN_KEYCHAIN_SERVICE` | `ai.opencoven.coven.remote-screen.<familiar>` |

- **`coven run coven-code --familiar <id>`**, streamed or not, and ordinary
  daemon launches: the variables are set when the familiar has a screen.
  Otherwise they are removed, so a screen named in your shell never reaches a
  familiar you did not give one.
- **Runtime Authority envelope launches**: never set; they are removed. An
  envelope promises not to widen the launch environment.
- **Scoped read launches**: never set. The child starts from an empty
  environment holding only what the envelope names.
- **Other harnesses** (Codex, Claude Code, GitHub Copilot CLI): untouched.

A launch for a familiar whose entry is no longer valid, or while
`remote-screens.toml` does not parse, is refused with a message naming the
file, instead of running without the screen it was given.

## coven doctor

`coven doctor` adds a `Remote screens` section, and a `remote-screen:<familiar>`
check in `--json`, for each familiar with a screen. It reports whether the host
resolves only to Tailscale addresses and warns when the keychain item is
missing. These checks only warn; they never make doctor fail. The JSON
message names neither the host nor the account. Doctor never connects.

## Related

- [`coven familiar create`](cli-familiar-create.md)
- [`coven doctor`](cli-doctor.md)
- [Engine contract: Environment](../ENGINE-CONTRACT.md#environment)
- [Safety model](../daemon/safety-model.md#remote-screens)
- [`COVEN_HOME` layout](../HOME-LAYOUT.md)
