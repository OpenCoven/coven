---
title: "Coven repository documentation index"
description: "Four-bucket navigation index for Coven guides, live contracts and specs, active plans, and historical records."
---

# Coven repository documentation

Use this index to find the right document in under two minutes and separate
**current truth on `main`** from **active plans** and **historical records**.

> **Public user docs vs. repo docs:** Public installation, CLI, daemon,
> harness, API, memory, and troubleshooting guides are canonical at
> **[docs.opencoven.ai](https://docs.opencoven.ai/)**
> (`OpenCoven/coven-docs`). This repository retains source-adjacent contracts,
> specs, contributor guides, and maintainer records that must evolve with the
> code. See [DOCS-MAINTENANCE.md](DOCS-MAINTENANCE.md) for ownership rules.

---

## 1. Start here & contributor guides

| Document | Purpose |
| --- | --- |
| [README.md](../README.md) | Project overview, install packages, quick start |
| [CONTRIBUTING.md](../CONTRIBUTING.md) | First-10-minutes checkout, DCO sign-off, architecture rules, PR workflow |
| [AGENTS.md](../AGENTS.md) | AI agent coordination: claims, task worktrees, CI gates, repo invariants |
| [development/dev-verification.md](development/dev-verification.md) | Local verification tiers (`--quick`, `--pr`, `--full`) vs. CI-only gates |
| [development/worktree-lifecycle.md](development/worktree-lifecycle.md) | Bounded task worktree allocation, publication, and safe pruning |
| [development/cli-core-functionality.md](development/cli-core-functionality.md) | Maintainer source map and verification loop for core CLI flows |
| [DOCS-MAINTENANCE.md](DOCS-MAINTENANCE.md) | Public-doc directory boundaries, `source_adjacent_reason`, and link rules |
| [SECURITY.md](../SECURITY.md) | Vulnerability reporting and security boundary |

Canonical public user entry points on `docs.opencoven.ai`:
[Getting started](https://docs.opencoven.ai/docs/guide/getting-started) ·
[CLI reference](https://docs.opencoven.ai/docs/cli) ·
[Daemon](https://docs.opencoven.ai/docs/daemon) ·
[Harnesses](https://docs.opencoven.ai/docs/harnesses) ·
[Local API](https://docs.opencoven.ai/docs/reference/api) ·
[Memory](https://docs.opencoven.ai/docs/memory-models) ·
[Troubleshooting](https://docs.opencoven.ai/docs/reference/troubleshooting)

---

## 2. Live architecture, contracts & specs

Where each kind of technical truth lives:

- **Top-level normative contracts (`docs/*.md`):** live daemon, API, lifecycle,
  and boundary contracts that must change with code.
- **Architecture & design records (`docs/architecture/`, `docs/design/`):**
  source-adjacent subsystem designs (Automations v1, mobile reconnection,
  Threads recovery, ordinary-chat admission, Ward coherence).
- **Normative protocol trees (`spec/`):** versioned wire/policy schemas and
  conformance suites (`coven-automations`, `coven-session-policy`,
  `device-pairing`).
- **Subsystem specifications (`specs/`):** component-level specs and research
  (`psyche`, `coven-agent-fs`, `coven-gateway-wire`, `coven-harness-capabilities`,
  `coven-session-artifacts`, `coven-session-permissions`, `coven-trust-layer`,
  `coven-channels`, `coven-familiar-spec`, `coven-group-chat`,
  `coven-handoff-packet`, `coven-multi-host-daemon`, `coven-workflow-standard`).
- **Public-doc pointer directories (`docs/reference/`, `docs/install/`,
  `docs/daemon/`, `docs/harnesses/`, etc.):** guarded by
  `scripts/check-docs-ownership.py`; pages either point to `docs.opencoven.ai`
  or declare a `source_adjacent_reason` in frontmatter.

Core live contracts in `docs/`:

| Document | Scope |
| --- | --- |
| [ARCHITECTURE.md](ARCHITECTURE.md) | Runtime topology, authority boundary, and managed engine boundary |
| [API-CONTRACT.md](API-CONTRACT.md) | Normative `coven.daemon.v1` request, response, error, and capability contract |
| [SESSION-LIFECYCLE.md](SESSION-LIFECYCLE.md) | Normative session state machine and persistence semantics |
| [HARNESS-ADAPTERS.md](HARNESS-ADAPTERS.md) | Built-in harness adapters, opt-in recipes, and adapter contract |
| [HOME-LAYOUT.md](HOME-LAYOUT.md) | `COVEN_HOME` ownership classes, naming, and retention contract |
| [ENGINE-CONTRACT.md](ENGINE-CONTRACT.md) | Process and license boundary with the managed `coven-code` engine |
| [STREAM-JSON.md](STREAM-JSON.md) | Structured JSONL stream protocol (`--stream-json`) |
| [SAFETY-MODEL.md](SAFETY-MODEL.md) & [AUTH.md](AUTH.md) | Trust boundary, project-root enforcement, and local IPC authentication |
| [CLAUDE-PERMISSIONS.md](CLAUDE-PERMISSIONS.md) | Claude Code permission and scoped-write sandbox policy |
| [ward-durability.md](ward-durability.md) | Ward power-loss durability and atomic evidence persistence |
| [authority-module-inventory.md](authority-module-inventory.md) | Decomposition inventory for authority modules (#806) |
| [reliability-scorecard.md](reliability-scorecard.md) | Release quality, recovery, and usefulness decision view |

---

## 3. Active plans & work tracking

GitHub Issues are the **sole live work tracker** ([work-tracking.md](work-tracking.md)).
When any dated plan snapshot disagrees with an issue, the issue wins.

| Document | Role |
| --- | --- |
| [plans/open-work.md](plans/open-work.md) | Reconciled maintainer ledger of every open plan/epic, landed slices, next unblocked step, and owner decisions |
| [ROADMAP.md](ROADMAP.md) | Public-facing shipped / now / next / later direction for OpenCoven, CastCodes, and Coven |
| [work-tracking.md](work-tracking.md) | Issue ownership rules, delivery evidence requirements, and migration receipt |
| [roadmaps/coven-automations-v1.md](roadmaps/coven-automations-v1.md) | Reviewed Automations v1 dependency graph (validated by `docs/roadmaps/drift-check.mjs`) |
| [roadmaps/coven-automations-readiness.md](roadmaps/coven-automations-readiness.md) | Executable native Automations audit map and release gates |
| [roadmaps/coven-automations-command-acceptance.md](roadmaps/coven-automations-command-acceptance.md) | Automations command acceptance matrix |

---

## 4. Historical & superseded records

Do not treat these documents as current implementation contracts or active work
trackers; they are preserved for decision history and audit traceability.

| Location | Status |
| --- | --- |
| [superpowers/README.md](superpowers/README.md) (`docs/superpowers/plans/`, `docs/superpowers/specs/`) | **Archived** dated implementation plans and design drafts |
| [MVP-PLAN.md](MVP-PLAN.md) | **Superseded** by [plans/open-work.md](plans/open-work.md) and [ROADMAP.md](ROADMAP.md) |
| [COMUX-DEMO-LOOP.md](COMUX-DEMO-LOOP.md) | **Historical** migration reference (CastCodes is the active primary workspace) |
| [release-notes-unified-cli.md](release-notes-unified-cli.md) | **Historical** `v0.1.1` unified CLI release notes |
| [chat-persistence.md](chat-persistence.md) | **Legacy** chat conversation persistence notes |
