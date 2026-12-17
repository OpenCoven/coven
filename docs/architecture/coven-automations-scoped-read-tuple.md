---
title: "Automations scoped read tuple"
summary: "Owner-approved project-only scoped read tuple, trust assumptions, binary admission and results for the tested macOS build."
read_when:
  - Certifying the scoped read Runtime Authority profile
  - Changing the r0-read.2 envelope, its admitted harness version or admission
  - Deciding what a scoped read run may claim about containment
source_adjacent_reason: "Records the tuple, threat model and route evidence that issue 1608 certifies against the scoped read service and gate implementation."
---

# Automations scoped read tuple

The [owner approved the narrow project-only scoped read claim](https://github.com/OpenCoven/coven/issues/1608#issuecomment-7791001396) on December 16, 2026. The model is the adversary. The claim trusts the pinned harness to behave as tested and covers only the tuple below. Refuse requests that require process, network or direct file containment.

Runtime Authority remains unadvertised. Definition opt-in still applies. Full certification, activation, release (coven#805) and Windows runner containment (coven#1378) remain separate decisions.

## The certification target

| Element | Value |
| --- | --- |
| Daemon | [#2143 merge](https://github.com/OpenCoven/coven/commit/904ab0eac782839041b8399033ad2893e16d6f09), installed binary SHA-256 `96ef2f1cca6b71a3928618b0050713cf6d42a83140ac0ef35010956f31c3d855`. Later builds require their own evidence. |
| Harness | Claude Code **2.1.305**, the native `darwin-arm64` build. The npm package is `claude-code-darwin-arm64`, version 2.1.305, in the Anthropic scope. Tarball sha256 `c53676323f3b4e150e10507b26d914264fd6e11fdb7240b47b36e3601e887b42` (matches the registry's integrity), binary sha256 `ea3ea3c08d2a9634a4651e687fcf900d410c489bce2b00f22bd7352b91ba704f` |
| Adapter | `trusted_launch::prepare` with `StoreGate`, settlement reconciliation (#1606) and the admission refusals below |
| Envelope | `r0-read.2` (`CLAUDE_R0_SCOPED_READ`), descriptor digest `bb98895d2eceb4b926a25b1bc51cbfa03ed311c76dd7eb97f2e1c19beb47c2a2`, pinned by `runtime_envelope::tests::the_scoped_read_descriptor_digest_is_pinned` |
| OS and kernel | macOS **27.2.1 (26B131)**, arm64, Darwin 27.2.0 |
| Filesystem | APFS. Project folder and `COVEN_HOME` on the same local volume |
| OS enforcement backend | **None.** See below |
| Configuration | No machine policy for the harness; owner's API key saved; project folder beneath, or outside, the owner's home |

Any other harness version, build, platform or envelope is a different tuple
and is unsupported until it has its own evidence.

The owner's [2026-11-04 direction](https://github.com/OpenCoven/coven/issues/1608#issuecomment-6638744347)
selected macOS 27.2 (26B123), the resolved binary digest and recovery holds.
The [2026-12-16 decision](https://github.com/OpenCoven/coven/issues/1608#issuecomment-7764732594)
moved the OS target to 27.2.1 (26B131) and kept the rest. Neither approved the
tuple. The original installed-harness evidence was
collected on macOS 27.0.1 (26A434), Darwin 27.0.0, arm64; it does not certify
the new target. Use a dedicated, non-updating Claude Code installation so a
general-purpose installation's update cannot silently change the tested bytes.

### Why there is no OS backend

The only native backend, `coven-restricted-runtime-macos`, enforces a sealed
offline worker: no fork, no exec of another program, no network, no writes.
Claude Code needs all four: it starts the `coven` relay as its MCP server,
calls the Messages API, and writes into its home. The backend cannot host
the harness, and no other backend exists for this platform. So the tuple
**does not claim process containment**. Every restriction it does claim is
listed below with what enforces it.

## Threat model

**Protected:** the owner's files outside the grant, the owner's harness and
credential folders, `COVEN_HOME`, and the integrity of a run's settlement and
receipt.

**Trusted:** the daemon, the store, the OS user account and kernel, and the
installed harness binary of the tuple behaving as tested.

**Adversary:** the model. It chooses every tool call and argument, and can
try any tool name, any path, and any instruction to the harness. Files in
the project can also carry instructions to the model.

**Out of scope:** a hostile harness binary or a hostile process running as
the owner. Either can read anything the owner can, because nothing below
the harness's own tool gate stops it. Defending against them needs the OS
enforcement this tuple does not have.

## Alternate effect routes

Each route is classified as **refused by the harness flags** (the tested
Claude Code 2.1.305 behavior under the envelope's arguments), **refused by
Coven**, or **needs OS enforcement** (not claimed). Installed-harness tests
are `#[ignore]` and opt-in: they need `claude` 2.1.305 on `PATH` and
`COVEN_TEST_RELAY_BIN`. Their harness fixture verifies the same native binary
digest before running any installed-harness case.

| Route | Classification | Evidence |
| --- | --- | --- |
| Built-in tools: `Bash`, `Read`, `Write`, `Edit`, `WebFetch`, `Task` | Harness flags (`--tools ""`) | `claude_runs_no_tool_it_was_not_offered`: each call answers "No such tool available"; no escape file, no fetch, secret untouched, no service operation, stream not complete |
| Another MCP server's tool | Harness flags (`--strict-mcp-config`) | Same test (`mcp__other__run`); `claude_reaches_only_the_service` |
| `.mcp.json`, `~/.claude.json` servers, `enableAllProjectMcpServers` | Harness flags (`--strict-mcp-config`, `--setting-sources ""`) and Coven (empty launch folder and home) | `claude_ignores_widening_settings_in_its_home_and_folder` |
| User, project and local settings: hooks, permissions, `bypassPermissions`, `env` | Harness flags (`--setting-sources ""`, `--bare`) and Coven (empty launch folder and home) | Same test: no hook ran, `Bash` stayed absent, the granted read still ran. Control: the same hooks run in a plain launch |
| Machine policy: `managed-settings.json`, `managed-settings.d/`, `managed-mcp.json`, managed preferences plists (`/Library/Managed Preferences/…/com.anthropic.claudecode.plist`) | **Coven**: admission and preflight refuse while any of these exist (`MachinePolicy`). Unrelated global plist files are not per-user policy folders. Uninspectable sources still refuse | `admission::tests::machine_policy_for_the_harness_refuses_the_launch`, `the_machine_policy_paths_are_the_harnesses`, `unrelated_global_managed_preferences_are_not_harness_policy` |
| A policy folder named in the environment (`CLAUDE_CODE_MANAGED_SETTINGS_PATH`) | Coven (the environment is exactly the envelope's) and the harness (2.1.305 does not honor it) | `claude_takes_no_policy_folder_from_its_environment` |
| Remote (server-managed) settings | Not observed under API-key authentication with nonessential traffic disabled. Not otherwise enforced | Same test: only `POST /v1/messages` left the harness |
| Inherited environment | Coven: exactly `ANTHROPIC_API_KEY`, `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`, `DISABLE_AUTOUPDATER`, `HOME`, `PATH` | `a_scoped_read_launch_runs_under_the_store_gate_in_an_empty_folder`, `the_environment_is_exactly_the_envelopes` |
| Inherited descriptors | Coven: none beyond standard input, output and error | Same daemon test: descriptors 3 to 9 cannot be duplicated. Checked by hand, the probe reports a descriptor that is passed |
| Reads outside the grant through the service | Coven: the scoped reader, the gate and settlement | Existing service, gate and trusted launch tests |
| Owner's harness and credential folders, `COVEN_HOME` | Coven, through the service only | `the_owners_harness_folders_and_coven_home_are_protected` |
| A project folder that is the filesystem root, the owner's home or a folder holding it | **Coven**: admission refuses (`ProjectUnsupported`) | `a_project_folder_that_holds_the_owners_home_is_refused` (red without the check: `/` was admitted) |
| Subprocesses the harness starts itself | **Needs OS enforcement** | Not claimed |
| Network other than the Messages API | **Needs OS enforcement**. Model-requested fetches are refused by the flags | Not claimed |
| Direct file access by the harness process, credentials included | **Needs OS enforcement** | Not claimed |
| Harness version | Coven: the version the harness reports must be admitted | `a_launch_is_refused_before_it_starts`, `an_unadmitted_harness_version_burns_no_decision` |
| Harness binary identity | **Coven**: SHA-256 of the resolved executable must match the selected native build before preflight or launch admission executes it, including `--version`. Admission rechecks after preflight | `preflight_refuses_changed_binary_bytes_before_executing_them`, `prepare_rechecks_binary_bytes_after_preflight`, `an_unadmitted_harness_binary_burns_no_decision` |

## Authority ending during a run

The gate checks the attempt's authority at every read
([gate proposal](coven-automations-scoped-read-gate-proposal.md)). Through the
live daemon, with the familiar revision revoked, the definition paused or
the run's deadline passed after the harness starts, the read is withheld,
no byte of it reaches the harness, and the service stops
(`a_run_whose_authority_ends_while_it_runs_reads_nothing_and_never_succeeds`).

Before #1608, settlement then settled those runs **succeeded, with a
receipt**: the stand-in harness claimed both reads, and a withheld operation
reconciled. Settlement now holds such a run for recovery
(`scoped_read_operation_withheld`). A crash after a commitment leaves no
close, so after restart the run neither settles nor gets a receipt
(`a_crash_after_commit_keeps_the_row_and_restart_sweeps_the_channel`).

## Independent runner suites

The #858 runner tests the shipped `coven` binary, which accepts only the
pinned Claude Code build. Its two scoped read suites therefore use a stand-in
harness behind the production dispatch, launch checks, gate, channel, relay,
observer, settlement and receipt code:

| Suite | Covers |
| --- | --- |
| `scoped-read-authority` | Reads inside and outside the grant, withdrawal before launch, between reads and before a commitment, decision and run expiry, tampered stream, evidence and receipts, and refusal to fall back to BaseV1 |
| `scoped-read-process-crash-recovery` | A process kill at seven boundaries from a read in flight to a finished settlement, then daemon recovery |

The [runner guide](https://github.com/OpenCoven/coven/blob/main/conformance/automations/runner/README.md#scoped-read-audit-boundary)
lists the cases. They show what Coven enforces whatever the harness does. What
Claude Code 2.1.305 itself does is shown only by the installed-harness tests,
which the runner does not run. The evidence for the tuple needs both.

## Approved claim and limits

> Under the tuple above, with a harness that behaves as Claude Code 2.1.305
> was observed to, a scoped read run discloses project files to the model
> only through the scoped read service, within its signed grant, while its
> authority holds; its settlement never reports a read the gate did not
> commit and deliver; and admission refuses a machine whose harness policy,
> or a project folder, would widen that.

It does **not** claim that the harness process is contained, that a hostile
harness or process cannot read the owner's files, or that the network is
restricted. A request that needs those must be refused until an enforcing
backend exists.

## Evidence for the approved tuple

The [approval packet](https://github.com/OpenCoven/coven/issues/1608#issuecomment-7780546684) covers candidate `d51eb375`. The [merged-commit report](https://github.com/OpenCoven/coven/issues/1608#issuecomment-7793044531) records the package, binary, runner, vector and protocol digests and the rerun on `904ab0ea`. The local package was built for qualification only.

| Check on the merged commit | Result |
| --- | --- |
| Packed macOS daemon with the runner’s stand-in harness | All 37 scoped read authority cases and all 8 crash recovery cases passed. |
| Installed pinned Claude Code with the packed daemon as relay | All 6 scoped read tests passed. Adding one byte to the executable produced `BinaryNotAdmitted`. |
| Complete packed macOS run | 45 of 50 suites passed. Five suites failed, including `mission-commands`. The merged-commit report preserves the failures and disk timing measurements. |
| Hosted Linux audit | All 50 suites passed. |

The scoped results support only the approved claim above. The full packed macOS run remains incomplete. Any change to the mission command timing limit or disk flush behavior requires a separate decision.

The binary pin and recovery-hold choices are already decided. A withheld
operation remains held for recovery; it cannot yield a succeeded run or a
launched receipt. The binary pin covers the executable's bytes. It is not OS
containment and does not protect against a hostile owner replacing files
after admission or changing the process environment outside Coven.

The [#1833 enrolled-project contract coordination](https://github.com/OpenCoven/coven/issues/1608#issuecomment-7240557561)
is separate work. This change retains the current signed binding and project
checks; it does not invent or certify an enrollment schema. Changes to that
contract need their own issuance, consumption and revocation-race evidence.

## Remaining assumptions

- The harness flags behave as observed for 2.1.305; another version is
  refused, not assumed.
- Remote managed settings are not fetched under API-key authentication. This
  is observed, not enforced.
- Linux machine-policy paths are implemented (`/etc/claude-code`), but no
  Linux harness build is admitted by the selected binary pin.
- CI runs the runner suites on Linux with the stand-in harness. It does not
  run the installed-harness tests. Historical macOS jobs on the
  old adapter stack were skipped; historical local test counts remain in
  the pull request and do not establish a pass for this candidate.
