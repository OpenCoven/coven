---
title: "Open work by plan"
description: "Maintainer ledger of every open Coven plan and epic: its open issues, what is already on main, the next unblocked step, and who decides."
source_adjacent_reason: "Tracks issue-level delivery state of this repository against its main branch."
---

# Open work by plan

_Reconciled 2026-12-06 against `main` at `0050dc5a`._

This page maps each open plan or epic to the issues still open under it, what
has already landed on `main`, the next step that nobody is blocked on, and who
has to decide anything before work can continue. It replaces the MVP-era
milestone board in [MVP-PLAN.md](../MVP-PLAN.md). The public direction remains
in the [roadmap](../ROADMAP.md).

GitHub issues stay the only work tracker, as
[work tracking](../work-tracking.md) requires. This page is a dated snapshot of
them. When it disagrees with an issue, the issue wins; refresh this page
instead of editing around it.

"Owner" below means the repository maintainer. An item marked **owner** is
waiting for a maintainer decision, not for engineering work.

## Summary

| Plan | Open issues under it | On `main` | Next unblocked step | Waiting on the owner |
|---|---|---|---|---|
| [#787](https://github.com/OpenCoven/coven/issues/787) Trusted-device reconnection | #1529–#1532, #1612, #1679, #1682, #1686, #1732, #1744, #1765, #1855, #1913 | Steps 1–3: relay client, v2 routing, authenticated migration; host-proof cancellation fix | #1530: build the relay-only two-Coven capture harness | push hosting (#1531), #1732 mechanism, closing #1765 |
| [#788](https://github.com/OpenCoven/coven/issues/788) Recovery and trusted-device introduction | none | Every planned slice | Owner decides where three untracked items go, then closes or narrows | yes |
| [#804](https://github.com/OpenCoven/coven/issues/804) Agent invocation contracts | none | Steps 1–5 | Rebuild the recovered attempt-observability patch on `main` | second-executor backend |
| [#806](https://github.com/OpenCoven/coven/issues/806) Authority-module concentration | none | Slices 1–6 | Publish slice 7 from `refactor/806-replay` | none |
| [#854](https://github.com/OpenCoven/coven/issues/854) Automations v1 program | #857, #858, #1378, #1608 | Gate A fixes, Gate B adapter, mission launch | Close the gaps named in the 2026-12-06 matrix | release go/no-go |
| [#857](https://github.com/OpenCoven/coven/issues/857) Run authority binding | #1313, #1378, #1608, #858, #1856, #1882, #1883, #1886 | Receipts, sidecar, scoped reads, trusted adapter, mission launch, Psyche attempt binding | Finish the #1608 certification steps on the packed artifact | #1608 tuple approval, delivery of drafts #1885 and #1887 |
| [#858](https://github.com/OpenCoven/coven/issues/858) Conformance and diagnostics | #1378, #1608, #1907, #1910 | Runner, diagnostics, Windows runner foundation, schedule (#1908) and reconciliation (#1909) previews | Track `events --after` (#1907) and `cancel` (#1910) through protected delivery | win32 refusal (#1378), SLOs |
| [#1183](https://github.com/OpenCoven/coven/issues/1183) Daemon-owned main session | #1137, #1182 | P1–P5 | #1182 assembly behind the admitted path, after #1137 | #1137 questions |
| [#1238](https://github.com/OpenCoven/coven/issues/1238) Psyche | #1230–#1237, #1629 | O2, O3, O4 design and plan, ADR 1 identity mapping | Land the recovered #1629 O4 implementation | psyche#12, #1232 D1–D7 |
| [#1442](https://github.com/OpenCoven/coven/issues/1442) Reproducible cloud environment | #1446 | Bootstrap and readiness scripts | none for an agent | Codex Cloud environment |
| [#1444](https://github.com/OpenCoven/coven/issues/1444) Autonomous issue-to-PR delivery | #1451, #1452, #1453 | Maintainer skill, preflight, allocator-aware handoff | none for an agent | Cloud environment |
| [#1716](https://github.com/OpenCoven/coven/issues/1716) Threads veto-window lifecycle | #1899, #1900 | Lifecycle qualification, replay recovery, post-marker orphan settlement | #1899: map the acceptance table to what is on `main` | restore-path review (#1900) |

Issues outside these plans are listed under [Standalone issues](#standalone-issues).

## Trusted devices

### #787 Seamless trusted-device reconnection

**Goal:** an enrolled phone reconnects without a QR code. Recognition is a device-key challenge. The relay comes first, with a private LAN fast path and automatic fallback, no linkage across Covens, and push-assisted approval.

**On `main`:**

- The reversible `suspended` device state (#1139).
- The returning-device transport contract (#1539) and the accepted v2 routing and wire profile (#1623).
- The outbound encrypted relay client (#1551) and its limit fixes (#1633, #1642, #1649, #1731).
- v2 rendezvous routing (#1677).
- Connection state and doctor (#1694), replay-nonce retention (#1712), and authenticated relay↔direct migration (#1718).
- The integrated v2 journeys (#1728, #1699) and relay follow-ups (#1754, #1787).
- The relay manager no longer cancels a pairing worker past the host proof (#1840), and the audited Noise transport dependency graph is restored (#1880).
- Per-room reopen timing in the v2 deadline tests (#1862).

**Open issues:**

| Issue | State | Next step |
|---|---|---|
| #1529 LAN discovery and fallback | design and dependency choice posted 2026-12-06 (`mdns-sd`, advertiser only) | **Owner:** accept the dependency and decide the privacy question it raises |
| #1530 Multi-Coven unlinkability | not started; needs #1529 | A relay-only two-Coven capture harness can start now |
| #1531 Push-assisted approval | not started | **Owner:** push provider and hosting |
| #1532 BLE introduction research | research note posted on the issue 2026-12-06 | **Owner** disposition |
| #1612 Relay manager reload cadence | draft #1675; claimed 2026-12-06 | Rebase #1675 onto `main` |
| #1679 v2 power-loss durability | harness chosen 2026-12-06 (`dm-log-writes` on Linux) | **Owner:** allow a privileged CI job; then build the harness |
| #1682 Windows and physical-device acceptance | not started | Native Windows journey; real-network mobile journey |
| #1686 Revocation during transmission | draft contract change posted 2026-12-06; it recommends the bounded window | **Owner:** decide on #1526 before any PR |
| #1732 Step-up grant binding after reissue | blocked | **Owner:** choose the mechanism on #1526 |
| #1744 Mobile transport extraction for Chat | extraction boundary, dependency closure and ABI shape posted 2026-12-06 | Review the checkpoint; then move code |
| #1765 Pairing worker cancelled mid-handshake | owner chose to change it (2026-11-27); fix and ordering test on `main` (#1840) | Two leftovers in its 2026-12-06 checkpoint (a stale README example, a tolerated lost room in the journey tests); then **owner** closes |
| #1855 v2 window room not reopened within 15 s | recurred once on `main` `b956a8cd` after #1862; did not reproduce on 2026-12-06 | Hosted cause unknown; #1913 records one sufficient cause |
| #1913 Relay connect budget spent on the first address | [Owner chose sequential shares on 2026-12-12](https://github.com/OpenCoven/coven/issues/1913#issuecomment-7653722726) | Verify fallback with a silent first address in both relay workers. Investigate #1855 separately. |

**Not covered by any issue:** an independent review of the cryptographic profile; physical Wi-Fi, cellular and NAT switching beyond #1682; and an explicit decision on sender-constrained resumption tokens, which were deliberately not shipped.

### #788 Recovery, trusted-device introduction, optional attestation

**On `main`:** owner introduction policy and CLI (#1535, #1541), local enrollment (#1546), N-of-M introductions (#1549), owner-root recovery and rotation (#1552, #1639), the optional passkey factor (#1556), and optional device and Apple App Attest attestation (#1558, #1650).

**Open issues:** none.

**Owner decision:** three items have no issue: remote or relay introduction transport, passkey account sign-in, and certification on physical devices and browsers. Each stays on #788 or moves to its own issue before the epic closes.

## Agents and authority modules

### #804 Agent invocation and delegation contracts

**On `main`:** ingress guardrails (#866), invocation correlation and revisioned events (#956, #1034), bounded delegation (#1369), `AgentLoop` behind the `Runner` facade (#1376), lifecycle bounds (#1420), the durable invocation record and delegated-child journal (#1425, #1536, #1537, #1542), and bounded durable admission (#1666).

**Open issues:** none. Steps 6–11 have no child issues.

**Next:** rebuild the recovered attempt-observability patch on `main` and publish it.

**Owner decision:** the production backend needed for a second real executor. On 2026-12-03 the owner chose the missing-resource rule for fenced adoption: an unknown resource keeps the attempt blocked until that resource's owner provides an authenticated containment attestation.

### #806 Authority-module concentration

**On `main`:** response and request mapping (#929, #930), the module inventory (#958, #1043), store schema initialization (#1033), and proposal slices 1–6 (#1456, #1579, #1631, #1634, #1654, #1665).

**Next:** reconcile the local `refactor/806-replay` branch with `main` and publish slice 7 alone. The merge queue takes one slice at a time.

**Remaining:** daemon transport and supervision in `daemon.rs` have not started, and dead compatibility paths have not been removed.

## Automations

### #854 Automations v1 program

**On `main`:** the tracker (#910), native readiness audits (#1060), and recent Gate A fixes (#1561, #1797, #1801, #1804, #1820). Both conformance manifests still report `productionReady: false`.

**Matrix:** refreshed on the issue on 2026-12-06 against `main` at `0050dc5a`. Two rows pass at a bounded scope and twelve are gaps, so it does not support changing the earlier no-go.

**Next:** work the gaps the matrix names; each has an owner or an issue there.

**Owner decision:** the exact-release go/no-go. The previous decision was no-go.

### #857 Run authority binding

**On `main`:**

- Receipt reads, the authority sidecar, no-launch receipts and the terminal-evidence inbox (#975, #980, #983, #989).
- Signed Threads decisions (#1602).
- The scoped-read stack (#1426, #1441, #1455, #1460, #1471).
- `mission.submit` scopes (#1598).
- The trusted Runtime Authority adapter (#1604), commitment reconciliation (#1671), and the launch-folder reaper (#1674).
- Psyche attempt binding: owner-local authenticated digest execution (#1881), pair dispatch bound to both worker enrollments (#1891), event-stream resume after restart (#1884), the retention report operation (#1888), one owner-submitted mission bound to its original attempt (#1889), and proposal-only and protected steps on that attempt (#1893).

**Open issues:**

| Issue | State | Next step |
|---|---|---|
| #1608 Scoped-read tuple certification | source and resolved-binary pin on `main` (#1889); draft #1637 is superseded | Finish the certification steps listed in its 2026-12-06 evidence comment; then **owner** tuple approval. A separate local-only tuple ID proposed on the issue awaits **owner** confirmation |
| #1313 Mission contract | contract, daemon commands, SDK, CLI and mission launch on `main` (#1889) | Record which release Chat pins; decide where the launch vectors live |
| #1378 Windows containment | containment and native fixtures on `main` | **Owner:** lift the win32 refusal in the runner, or keep it |
| #1882 Cancel an exact sessionless Psyche attempt | draft #1885, qualified | **Owner:** review and deliver #1885 |
| #1883 Psyche event subscription | subscriber on `main` (#1884) | Record the remaining installed-pair qualification |
| #1886 Retention mission on its original attempt | #1888 and #1889 on `main`; draft #1887 on a stale base | Merge `main` into #1887; Compass observation |
| #1856 Reopen a completed mission report | draft #1858 | Rebase #1858 onto `main`, which now carries mission launch (#1889) |

**Not covered by any issue:** the approval lifecycle (requested, approved, consumed) for R1–R4 runs.

### #858 Conformance and operator diagnostics

**On `main`:** the independent runner (#1006), diagnostics and explain (#1381, #1386, #1515, #1519, #1621), `automations retry` (#1572), and the Windows runner foundation (#1384, #1385, #1389).

**Operator commands, filed 2026-12-06:** `events --after` (#1907), `schedule --dry-run` (#1908), `reconcile --dry-run` (#1909) and `cancel` (#1910).

**Remaining with no issue:** continuity, privacy and full-profile suites; the golden-scenario set; load and SLO harnesses; fault suites; and consumer canaries.

**Owner decisions:** the win32 refusal (#1378) and SLO ratification.

## Main session and chat context

### #1183 Daemon-owned main session

**On `main`:** phases P1–P5 (#1184, #1186, #1269, #1321, #1324, #1349, #1307, #1365, #1374, #1390, #1397).

| Issue | State | Next step |
|---|---|---|
| #1137 Ordinary-chat context admission | blocked; every intent is refused | **Owner:** answer the context-binding and receipt-reconciliation questions in a decision PR against `docs/architecture/ordinary-chat-context-admission-v1.md` |
| #1182 Memory priming | gated by #1137 | Slice 1 asks admission at each fresh conversation and logs the refusal. The source list, caps and assembly wait on #1137 |

**Not covered by any issue:** an installed-runtime matrix that covers one shared mobile and desktop flow.

## Psyche

### #1238 Psyche

**On `main`:** the O2 and O3 contracts (#732, #753, #754), the O4 design (#1627), the O4 plan (#1630), and the ADR 1 mapping of the historical identityRebind guarantees (#1832).

| Issue | State | Next step |
|---|---|---|
| #1230 Real-Coven authority conformance | partial | Land O4 (#1629), design O5–O8, implement the identityRebind mapping |
| #1629 O4 adoption lookup | design and plan only | Reconcile the recovered candidate with `main` |
| #1237 Identity and session binding | not started | Needs #1230 |
| #1235 Typed Telegram transports | not started | Activation on psyche#12, then a transport plan |
| #1236 Access, routing and commands | not started | Needs #1235 and #1237 |
| #1234 Delivery and streaming | not started | Needs #1235 and #1237 |
| #1232 Media and interactions | not started | **Owner:** decisions D1–D7 |
| #1233 Reliability and operations | not started | **Owner:** webhook decisions |
| #1231 Parity, migration and release | not started | **Owner:** canary shadow mode against P-36 |

The Telegram work in #1231–#1236 is implemented in OpenCoven/psyche. Coven owes the producer contracts and the real-daemon conformance packet in #1230.

## Cloud delivery workflow

### #1442 Reproducible cloud environment

**On `main`:** bootstrap and readiness scripts (#1459, #1465), the container matrix (#1482), and the installer bounds (#1538, #1544, #1632).

**Open issues:** #1446, which needs a managed run.

**Owner decision:** create the Codex Cloud environment for this repository. No agent step remains until it exists.

### #1444 Autonomous issue-to-PR delivery

**On `main`:** the maintainer skill and checkpoint validator (#1573), the publication preflight with a blocked handoff (#1575), and the allocator-aware branch handoff (#1819).

| Issue | State | Next step |
|---|---|---|
| #1451 Maintainer skill | delivered locally | **Owner:** managed Cloud resume, or a waiver |
| #1452 Publication preflight | fix on `main` (#1819) | Needs a managed Cloud run for the live publication and blocked-handoff acceptance |
| #1453 Reliability scorecard | three local pilots | Needs the Cloud environment |

## Threads veto-window lifecycle

### #1716 Audit lifecycle and criterion 4

**On `main`:** the lifecycle and read-only census qualification (#1850), recovery of newly opened veto windows from committed replay inputs (#1876), and settlement of proven post-marker orphaned windows after their deadline (#1894).

| Issue | State | Next step |
|---|---|---|
| #1899 Close recoverable damaged windows (option A) | partly on `main` through #1876 and #1894 | Map each row of its acceptance table to `main`; record the Threads pin |
| #1900 Owner-only restore for quarantined proposals | not started; depends on #1899's held disposition | Confirm the held disposition is on `main`, then implement |

Residual integrity handling stays on #1716. Option B, an owner-attested close reason, is tracked in OpenCoven/coven-threads.

## Standalone issues

| Issue | State | Next step |
|---|---|---|
| #924 Identity-bound Ward disposal | Windows half on `main` (#955) | **Owner:** choose Option A or B for Unix |
| #1067 macOS piped-lifecycle flakes | only row 11 is open | Markers inside the startup-pass reconciliation |
| #1227 Windows suite failures | most families closed | #1067 row 11, #1413 acceptance |
| #1413 Template rejection reasons | delivered in #1574; files and Python suites verified on `main` 2026-12-06 | PowerShell suites on a Windows host; independent review or waiver |
| #1701 Engine update and activation | pin side on `main`; rest in draft #1703, which merges with `main` with one conflict | Publish the merge of `main` into #1703 |
| #1702 Codex familiar-chat plugin | not started on `main` | Recover and publish the candidate |
| #1736 Ward-bound session execution | not on `main`; candidate lost | **Owner:** rebuild from the rescued diff, or retire |
| #1738 Claude canonical spawn policy | both halves delivered (#1742, coven-code#468); engine 0.9.3 pinned | One behavior check against the pinned engine; then **owner** closes |
| #1768 Release v0.5.1 | published 2026-11-28 from `9415c309`; v0.5.2 followed on 2026-11-29 | Postflight is recorded on #1836; **owner** closes |
| #1792 Denied-only hardlinks | fixed in #1813 | **Owner:** authorize the installed native retry |
| #1798 chrono advisories | owner chose `jiff` (2026-11-27); slice 1, the timestamp facade, on `main` (#1841) | Slice 2: move the scheduler's zone code off `chrono-tz` |
| #1805 Castle folder sync | #1809, #1815, #1830 | Registry install receipt; Linux and Windows named-Castle journeys |
| #1811 familiar-edit audit flake | phase markers on `main` (#1839); under load the wait is on the process-wide Ward write and audit lock | No failure reproduced; continue from its 2026-12-06 checkpoint |
| #1814 run-budget adapter flake | spawn serialization on `main` (#1842); failed two of the last three pushes to `main` on macOS; fix in #1904 | After #1904 lands, read the next push to `main` |
| #1833 Daemon-owned Project entity | candidate preserved, not published | Name the owner who publishes the `projectsV1` producer revision |
| #1834 Owner grants for Claude scoped writes | grants file and unit tests on `main` (#1853) | **Owner:** authorize the hardware qualification |
| #1835 Package verification instructions | `AGENTS.md` fixed in #1838; `CONTRIBUTING.md` in #1919; clean-checkout runs recorded on the issue | **Owner:** review #1919 |
| #1836 Six-improvement coordination | open | Rollup of #1768 with #1805, #1814, #1835, #1701, #1833 and #1612; closes when each has its outcome |
| #1837 AGENTS.md gate instructions | delivered in #1838 | **Owner** closes |
| #1843 macOS spawn race in integration tests | all ten listed binaries serialized on `main` (#1845, #1848); a PTY residual is measured and prototyped off-tree | Deliver the PTY change from its 2026-12-06 follow-up |
| #1844 macOS spawn race in production code | reproduced in the daemon on `main`; fix prototyped off-tree | **Owner:** choose an option; then deliver the prototype |
| #1847 Concurrent daemon start lock timeout | fix on `main` (#1851) holds under load; draft #1852 is superseded except for two tests | Replace #1852 with its two tests; then **owner** closes |
| #1854 Budgeted resume of pre-v1 histories | reproduced with a failing test; fix prototyped off-tree | Deliver the prototype from its 2026-12-06 checkpoint |
| #1890 Engine bump token rejected | blocked | **Owner:** replace both tokens, then dispatch `engine-bump.yml` |
| #1895 ShellCheck 0.12 tag validation | fix in #1918 | **Owner:** review #1918 |
| #1896 Redact replay test diagnostics | fix in #1676; the unexpected-success path still formats the result | Close that gap or waive it; confirm the CodeQL alert closes on `main` |
| #1901 Castle sync root and identity-file refusal | not started | Daemon-boundary regressions first |
| #1911 Dependabot auto-merge startup failure | every run fails at startup since 2026-12-03; candidate fix in #1916 | **Owner:** review #1916 |
| #1912 Dependabot alerts in `packages/openclaw-coven` | 21 alerts not fixed by an open PR | Find what pins `tar` and `minimatch` |
| #1914 Coven Calls never reach a terminal state | not started | Terminal patch on every exit path, tests first |
| #1915 `setup_cli` failures under heavy macOS load | recorded at load average 31 to 47; not seen on hosted CI | Reproduce at a lower, stated load |
| #1917 `v2_journeys` failures under heavy macOS load | recorded at load average 27 and above; one failure poisons the shared test lock | Poison recovery on the test lock; reproduce at a stated load |

## Refreshing this page

1. Fetch `origin`, then list open issues over the REST API.
2. For each plan, check its open children and the merged PRs linked from their timelines.
3. Count a requirement as delivered only when `main` has the change and any required native, hosted or owner evidence is recorded on the issue.
4. Update the date at the top and the summary table in the same change.
