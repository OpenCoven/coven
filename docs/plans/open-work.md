---
title: "Open work by plan"
description: "Maintainer ledger of every open Coven plan and epic: its open issues, what is already on main, the next unblocked step, and who decides."
source_adjacent_reason: "Tracks issue-level delivery state of this repository against its main branch."
---

# Open work by plan

**Status: Active ledger** — _reconciled 2026-12-13 against `main` at `8e40af6f`._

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
| [#787](https://github.com/OpenCoven/coven/issues/787) Trusted-device reconnection | #1529–#1532, #1612, #1679, #1682, #1686, #1732, #1744 | Steps 1–3: relay client, v2 routing, authenticated migration, relay connect budget (#2057) | Review open capture/harness PRs #1943 (#1529), #1934 (#1530), #1675 (#1612) | push hosting (#1531), #1529/#1686/#1732 decisions |
| [#788](https://github.com/OpenCoven/coven/issues/788) Recovery and trusted-device introduction | none | Every planned slice | Owner decides where three untracked items go, then closes or narrows | yes |
| [#804](https://github.com/OpenCoven/coven/issues/804) Agent invocation contracts | none | Steps 1–5 | Rebuild the recovered attempt-observability patch on `main` | second-executor backend |
| [#806](https://github.com/OpenCoven/coven/issues/806) Authority-module concentration | none | Slices 1–6 | Review and land slice 7 in PR #1931 (`refactor/806-reservation-release`) | none |
| [#854](https://github.com/OpenCoven/coven/issues/854) Automations v1 program | #857, #858, #1378, #1608 | Gate A fixes, Gate B adapter, mission launch, all four operator commands (#1907–#1910) | Close remaining gaps in the #854 matrix | release go/no-go |
| [#857](https://github.com/OpenCoven/coven/issues/857) Run authority binding | #1313, #1378, #1608, #858, #2015 | Receipts, sidecar, scoped reads, trusted adapter, mission launch, Psyche attempt binding/cancel/stop/checker (#1885, #1923, #2049, #2073) | Finish #1608 certification on packed artifact; finish #2015 qualification | #1608 tuple approval |
| [#858](https://github.com/OpenCoven/coven/issues/858) Conformance and diagnostics | #1378, #1608 | Runner, diagnostics, Windows runner foundation, `events` (#1922), `schedule --dry-run` (#1984), `reconcile --dry-run` (#1983), `cancel` (#2065) | Continuity/fault/SLO suites once scoped | win32 refusal (#1378), SLOs |
| [#1183](https://github.com/OpenCoven/coven/issues/1183) Daemon-owned main session | #1137, #1182 | P1–P5 | Review #1182 slice 1 in PR #1935 | #1137 questions |
| [#1238](https://github.com/OpenCoven/coven/issues/1238) Psyche | #1230, #1237 | O2, O3, O4 implementation and docs (#2060, #2072), role catalogs v1/v2 (#1981, #1999), qualification command (#1941) | Complete #1230 real-Coven authority conformance (O5–O8 and identityRebind) | #1230 conformance sign-off |
| [#1442](https://github.com/OpenCoven/coven/issues/1442) Reproducible cloud environment | #1446 | Bootstrap and readiness scripts | none for an agent | Codex Cloud environment |
| [#1444](https://github.com/OpenCoven/coven/issues/1444) Autonomous issue-to-PR delivery | #1451, #1452, #1453 | Maintainer skill, preflight, allocator-aware handoff | none for an agent | Cloud environment |
| [#1716](https://github.com/OpenCoven/coven/issues/1716) Threads veto-window lifecycle | #1899, #1900 | Lifecycle qualification, replay recovery, post-marker settlement, Threads 0.3.0 pin (#1951, #2026), human-approval and no-veto tests (#2037, #2066) | Land PR #1988 (#1899), then stacked PR #2044 (#1900) | restore-path review (#1900) |
| [#1962](https://github.com/OpenCoven/coven/issues/1962) Verifiable familiar reply attribution | #1972, #1973, #1974, #1975 | `coven.reply_attribution.v1` contract and daemon/CLI/OpenClaw producer support (#1963, #1978) | Qualify desktop/mobile clients (#1972); track profile limits (#1975) | access-check decision (#1973) |
| [#1994](https://github.com/OpenCoven/coven/issues/1994) Native Coven TUI and engine retirement | #1997, #2012 | Opt-in native TUI (#2000), native chat/review & `coven-workspace` (#2021), synthetic Messages reader (#2054) | Continue familiar workspace slices on #2012 | engine retirement release (#1997) |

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
- Per-room reopen timing in the v2 deadline tests (#1862), per-room host-upgrade counting (#2056), sequential relay connect budget across resolved addresses (#2057, closing #1913), and write publication before capture snapshots (#2069).
- Issues #1765, #1855, and #1913 are closed.

**Open issues:**

| Issue | State | Next step |
|---|---|---|
| #1529 LAN discovery and fallback | privacy capture oracle open in PR #1943; `mdns-sd` design posted | **Owner:** accept the dependency and decide the privacy question; review #1943 |
| #1530 Multi-Coven unlinkability | relay-only two-Coven capture harness open in PR #1934 | Review and land #1934; full LAN path waits on #1529 |
| #1531 Push-assisted approval | not started | **Owner:** push provider and hosting |
| #1532 BLE introduction research | research note posted on the issue 2026-12-06 | **Owner** disposition |
| #1612 Relay manager reload cadence | open PR #1675 | Rebase and verify #1675 against current `main` |
| #1679 v2 power-loss durability | harness chosen 2026-12-06 (`dm-log-writes` on Linux) | **Owner:** allow a privileged CI job; then build the harness |
| #1682 Windows and physical-device acceptance | not started | Native Windows journey; real-network mobile journey |
| #1686 Revocation during transmission | draft contract change posted 2026-12-06; recommends bounded window | **Owner:** decide on #1526 before any PR |
| #1732 Step-up grant binding after reissue | blocked | **Owner:** choose the mechanism on #1526 |
| #1744 Mobile transport extraction for Chat | extraction boundary, dependency closure and ABI shape posted 2026-12-06 | Review the checkpoint; then move code |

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

**Next:** review and land slice 7 (proposal reservation release) in PR #1931 (`refactor/806-reservation-release`). The merge queue takes one slice at a time.

**Remaining:** daemon transport and supervision in `daemon.rs` have not started, and dead compatibility paths have not been removed.

## Automations

### #854 Automations v1 program

**On `main`:** the tracker (#910), native readiness audits (#1060), Gate A fixes (#1561, #1797, #1801, #1804, #1820), and all four `#858` operator commands (#1922, #1983, #1984, #2065). Both conformance manifests still report `productionReady: false`.

**Matrix:** refreshed on the issue on 2026-12-06 against `main` at `0050dc5a`. Two rows pass at a bounded scope and twelve are gaps, so it does not support changing the earlier no-go.

**Next:** work the remaining gaps the matrix names and refresh the matrix once #1608 and #1378 resolve.

**Owner decision:** the exact-release go/no-go. The previous decision was no-go.

### #857 Run authority binding

**On `main`:**

- Receipt reads, the authority sidecar, no-launch receipts and the terminal-evidence inbox (#975, #980, #983, #989).
- Signed Threads decisions (#1602).
- The scoped-read stack (#1426, #1441, #1455, #1460, #1471).
- `mission.submit` scopes (#1598).
- The trusted Runtime Authority adapter (#1604), commitment reconciliation (#1671), and the launch-folder reaper (#1674).
- Psyche attempt binding: owner-local authenticated digest execution (#1881), pair dispatch bound to both worker enrollments (#1891), event-stream resume after restart (#1884), the retention report operation (#1888), one owner-submitted mission bound to its original attempt (#1889), proposal-only and protected steps on that attempt (#1893), exact attempt cancellation before host admission (#1885), authenticated verifier failure settlement (#1923), pending mission receipt explanation (#2047), authenticated owner stop after worker entry (#2049), and retained Psyche checker evidence (#2073).
- Issues #1856, #1882, #1883, and #1886 are closed.

**Open issues:**

| Issue | State | Next step |
|---|---|---|
| #1608 Scoped-read tuple certification | source and resolved-binary pin on `main` (#1889); draft #1637 open for follow-up | Finish certification on the packed artifact; then **owner** tuple approval and local-only tuple ID confirmation |
| #1313 Mission contract | contract, daemon commands, SDK, CLI and mission launch on `main` (#1889) | Record which release Chat pins; decide where the launch vectors live |
| #1378 Windows containment | containment and native fixtures on `main` | **Owner:** lift the win32 refusal in the runner, or keep it |
| #2015 Authenticated owner stop after Psyche worker entry | producer implementation landed in #2049 | Finish installed-pair qualification and close once acceptance evidence is recorded |

**Not covered by any issue:** the approval lifecycle (requested, approved, consumed) for R1–R4 runs.

### #858 Conformance and operator diagnostics

**On `main`:** the independent runner (#1006), diagnostics and explain (#1381, #1386, #1515, #1519, #1621), `automations retry` (#1572), the Windows runner foundation (#1384, #1385, #1389), and all four operator commands filed on 2026-12-06: `events --after` (#1922, closing #1907), `schedule --dry-run` (#1984, closing #1908), `reconcile --dry-run` (#1983, closing #1909), and `cancel` (#2065, closing #1910).

**Remaining with no issue:** continuity, privacy and full-profile suites; the golden-scenario set; load and SLO harnesses; fault suites; and consumer canaries.

**Owner decisions:** the win32 refusal (#1378) and SLO ratification.

## Main session and chat context

### #1183 Daemon-owned main session

**On `main`:** phases P1–P5 (#1184, #1186, #1269, #1321, #1324, #1349, #1307, #1365, #1374, #1390, #1397).

| Issue | State | Next step |
|---|---|---|
| #1137 Ordinary-chat context admission | blocked; every intent is refused | **Owner:** answer the context-binding and receipt-reconciliation questions in a decision PR against `docs/architecture/ordinary-chat-context-admission-v1.md` |
| #1182 Memory priming | gated by #1137; slice 1 open in PR #1935 | Review and land PR #1935; source list, caps and assembly wait on #1137 |

**Not covered by any issue:** an installed-runtime matrix that covers one shared mobile and desktop flow.

## Psyche

### #1238 Psyche

**On `main`:** the O2 and O3 contracts (#732, #753, #754), the O4 design and plan (#1627, #1630), the O4 adoption-resolution implementation and bounded contract docs (#2060, #2072, closing #1629), the ADR 1 identityRebind mapping (#1832), the role-catalog v1/v2 contracts (#1981, #1999), the single-command Psyche qualification harness (#1941), mismatched-install refusal qualification (#2007), and Doctor familiar-order validation (#2022). Issues #1231–#1236 (Telegram work implemented in `OpenCoven/psyche`) are closed in `OpenCoven/coven`.

| Issue | State | Next step |
|---|---|---|
| #1230 Real-Coven authority conformance | partial; O4 landed (#2060) | Design O5–O8, implement the identityRebind mapping, and record real-daemon conformance acceptance |
| #1237 Identity and session binding | not started | Needs #1230 |

Coven owes the producer contracts and the real-daemon conformance packet in #1230; Telegram runtime work lives in `OpenCoven/psyche`.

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

**On `main`:** the lifecycle and read-only census qualification (#1850), recovery of newly opened veto windows from committed replay inputs (#1876), settlement of proven post-marker orphaned windows after their deadline (#1894), Threads `0.3.0` pin and owner-only outcome-unknown close (#1951, #2026), and human-approval / no-veto restart tests (#2037, #2066).

| Issue | State | Next step |
|---|---|---|
| #1899 Close recoverable damaged windows (option A) | open PR #1988 | Finish Windows path checks and land #1988 |
| #1900 Owner-only restore for quarantined proposals | stacked open PR #2044 (depends on #1899) | **Owner:** review restore path (including untrusted-only windows with retained replay copy) and land after #1988 |

Residual integrity handling stays on #1716. Option B, an owner-attested close reason, is tracked in `OpenCoven/coven-threads`.

## Familiar reply attribution

### #1962 Require verifiable familiar reply attribution and traceable continuation

**On `main`:** the `coven.reply_attribution.v1` contract (#1963) and daemon/CLI/OpenClaw producer support (#1978).

| Issue | State | Next step |
|---|---|---|
| #1972 Desktop and mobile client qualification | open | Qualify desktop and mobile clients against `coven.reply_attribution.v1` |
| #1973 Access check on existing session read and input routes | open | **Owner:** decide whether existing read/input routes get an access check |
| #1974 Per-principal access and revocation | blocked | Needs #1237 (gated by #1230) |
| #1975 Profile limits | open | Track shared capability docs, receipt sources, granularity, and client helpers |

## Native TUI and engine retirement

### #1994 Ship the native Coven TUI and retire the Coven Code engine

**On `main`:** the opt-in native Rust TUI (`coven tui --native` / `COVEN_NATIVE_TUI=1`, #2000), daemon-attributed native chat and scoped review in `crates/coven-workspace` (#2021), scoped synthetic Messages reads in `crates/coven-messages-reader` (#2054), and expanded shared task worktree/branch limits (#1990, #2020).

| Issue | State | Next step |
|---|---|---|
| #2012 Familiar workspace for native TUI and optional GPUI app | active (initial slices landed in #2021 and #2054) | Continue live client, scoped record comparison, and GPUI companion slices |
| #1997 Retire the Coven Code engine after client migrations | gated | Wait for native TUI, Chat, and Cave migrations; then **owner** approves the retirement release |

## Standalone issues

| Issue | State | Next step |
|---|---|---|
| #924 Identity-bound Ward disposal | Windows half on `main` (#955) | **Owner:** choose Option A or B for Unix |
| #1067 macOS piped-lifecycle flakes | wake-phase tracing (#2075) and child fingerprint separation (#2078) landed on `main` | Observe full source suites on `main` and close row 11 once clean |
| #1227 Windows suite failures | most families closed; Windows Rust legs moved to merge queue (#1933) | Track #1067 row 11 and #1413 acceptance |
| #1413 Template rejection reasons | delivered in #1574; files and Python suites verified on `main` 2026-12-06 | PowerShell suites on a Windows host; independent review or waiver |
| #1702 Codex familiar-chat plugin | not started on `main` | Recover and publish the candidate |
| #1736 Ward-bound session execution | not on `main`; candidate lost | **Owner:** rebuild from the rescued diff, or retire |
| #1792 Denied-only hardlinks | fixed in #1813 | **Owner:** authorize the installed native retry |
| #1798 `chrono` / `chrono-tz` advisories | owner chose `jiff` (2026-11-27); slice 1 timestamp facade on `main` (#1841); stacked local branches in progress | Publish stacked `jiff` slices after full verification |
| #1833 Daemon-owned Project entity | open PR #1982 | Review and land #1982 |
| #1834 Owner grants for Claude scoped writes | grants file and unit tests on `main` (#1853) | **Owner:** authorize the hardware qualification |
| #1836 Six-improvement coordination | rollup; #1768, #1805, #1814, #1835, #1701 closed; #1833 (#1982) and #1612 (#1675) remain open | Close once #1833 and #1612 land |
| #1844 macOS pipe-inheritance race in production code | short-lived child descriptor hygiene landed (#1936); setup-probe follow-up in local verification | Publish and land the setup-probe cleanup follow-up |
| #1890 Engine bump token rejected | blocked | **Owner:** replace both tokens, then dispatch `engine-bump.yml` |
| #1901 Castle sync root and identity-file refusal | Unix workspace-overlap refusal landed (#1929); Windows folder identity split to #2003 | Deliver identity-file (`SOUL.md`, `IDENTITY.md`, `ward.toml`) sync refusal |
| #1914 Coven Calls terminal lifecycle | open PR #1947 | Review and land #1947 |
| #1928 Psyche and Coven Host integration readiness | Host qualification harness open in PR #1937; Psyche pin updated (#1939, #1941) | Review and land #1937 and keep the readiness matrix current |
| #1942 CI runner cost and Linux onboarding smoke | Linux PR onboarding smoke, dissolved merge-group cancellation, Dependabot grouping (#1944) and browser-tooling fix (#2031) on `main` | Confirm post-merge CI cost/smoke targets and close |
| #1952 Memory graph store (G1–G9 in `crates/coven-memory`) | active local worktree (`feat/graph-store-g1-g2`) | Finalize G1–G2 and confirm G3/G4/G5 consumer interfaces |
| #1953 Coven Calls ledger compaction | open | Add bounded retention / incremental storage after #1914 settles |
| #1961 Windows `cargo clippy` findings | open | Resolve Windows-only clippy findings and add Windows clippy coverage |
| #1970 Tailnet Mac computer tool target | open PR #1976 | Review and land #1976 |
| #2003 Castle overlap folder identity on Windows | open PR #2038 | Review and land #2038 |
| #2011 Protected operation for applying one verified rehearsal artifact | open | **Owner:** decide whether Coven and Threads admit a distinct protected operation |
| #2074 Adapter model discovery for Wand | active local worktree (`feat/wand-model-discovery`) | Finish verification and publish PR |

## Refreshing this page

1. Fetch `origin`, then list open issues over the REST API.
2. For each plan, check its open children and the merged PRs linked from their timelines.
3. Count a requirement as delivered only when `main` has the change and any required native, hosted or owner evidence is recorded on the issue.
4. Update the date at the top and the summary table in the same change.
