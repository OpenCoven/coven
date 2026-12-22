---
title: "Coven codebase map"
description: "Repository layout, Rust-authority vs. TypeScript-integration boundaries, workspace crate roles, and internal navigation for the largest crates/coven-cli modules."
source_adjacent_reason: "Maintainer navigation map tied directly to workspace crates, packages, scripts, and module boundaries."
---

# Coven codebase map

Use this map to jump directly to the right crate, package, or module. For runtime
topology and trust rules, see [ARCHITECTURE.md](../ARCHITECTURE.md). For the
decomposition plan of the largest authority modules, see
[authority-module-inventory.md](../authority-module-inventory.md).

## Authority boundary in one glance

- **Rust (`crates/*`) is the authority layer.** Process launch, `projectRoot` /
  `cwd` enforcement, PTY lifecycle, SQLite persistence, local IPC serving, Ward
  and Threads gates, Automations scheduling, and mobile cryptographic pairing
  all live in Rust.
- **TypeScript / JS (`packages/*`, `npm/*`) is thin integration and
  distribution surface.** Wrappers, channel connectors, and the optional
  OpenClaw plugin never become the trust boundary.
- **Managed engine (`coven-code`) is an external process boundary**, never a
  Rust dependency ([ENGINE-CONTRACT.md](../ENGINE-CONTRACT.md)).

## Workspace crates (`crates/`)

| Crate | Kind | Role | README |
| --- | --- | --- | --- |
| `crates/coven-cli` | Library (`coven_cli`) + Binary (`coven`) | Core CLI, local daemon, IPC API (`coven.daemon.v1`), SQLite store, harness adapters, Automations, mobile gateway, Ward/Threads gates, and TUI | [README](../../crates/coven-cli/README.md) |
| `crates/coven-client` | Library (`opencoven-coven-client` / `coven_client`) | Owner-adjacent Rust client: daemon discovery, same-user Unix socket / Windows named-pipe IPC, health probes, reply attribution helpers | [README](../../crates/coven-client/README.md) |
| `crates/coven-afs` | Library | AgentFS SPEC v0.4-compatible SQLite virtual filesystem with copy-on-write overlay, audit log, KV store, and optional loopback NFSv3 validation export (`mount` feature) | [README](../../crates/coven-afs/README.md) |
| `crates/coven-agents` | Library | Provider-neutral agent loop, invocation journal, bounded delegation, and durable runner primitives | [README](../../crates/coven-agents/README.md) |
| `crates/coven-memory` | Library + binary | Archival memory layer for familiars: local `fastembed` embeddings, `turbovec` ANN index, SQLite document metadata | [README](../../crates/coven-memory/README.md) |
| `crates/coven-relay` | Library + binary | Stateless WebSocket relay bridging the Coven mobile gateway and paired iOS clients | [README](../../crates/coven-relay/README.md) |
| `crates/coven-workspace` | Library | Read-only familiar workspace model (transcript index, scoped review, board/reader views) built on `coven-client` | [README](../../crates/coven-workspace/README.md) |
| `crates/coven-messages-reader` | Library | Scoped in-memory Messages reader for synthetic native-view qualification | [README](../../crates/coven-messages-reader/README.md) |
| `crates/coven-conformance-supervisor` | Library + binary | Independent Windows Job Object audit process supervisor (`coven.automations.windows-job-supervisor.v1`) for conformance runner isolation | [README](../../crates/coven-conformance-supervisor/README.md) |
| `crates/coven-restricted-runtime` | Library | Single-use restricted worker controller contract (requires a reviewed OS backend for enforcement) | [README](../../crates/coven-restricted-runtime/README.md) |
| `crates/coven-restricted-runtime-macos` | Library | macOS Seatbelt backend for `coven-restricted-runtime` (conformance evidence, not session-policy support) | [README](../../crates/coven-restricted-runtime-macos/README.md) |

## TypeScript, npm, and supporting directories

| Path | Role |
| --- | --- |
| `npm/coven/` & `npm/coven-platform-template/` | Published `@opencoven/cli` universal npm wrapper and platform-package manifest template (`optionalDependencies` dispatch) |
| `packages/openclaw-coven/` | Opt-in `@opencoven/coven` OpenClaw ACP runtime plugin bridging OpenClaw to the local Coven daemon over IPC |
| `packages/channels/` | `@opencoven/channels` Discord and Telegram connector adapters |
| `packages/cli/` | Legacy pre-`npm/coven` CLI wrapper scaffold (retained pending doc-guard and brand-asset consolidation; `npm/coven` is the published wrapper) |
| `conformance/` | Independent Automations conformance and audit runner (`conformance/automations/runner/`) |
| `spec/` & `specs/` | Normative wire/policy specs (`spec/`) and subsystem specifications/research (`specs/`) |
| `scripts/` | Local verification (`dev-verify.sh`, `dev_verify.py`), policy/privacy/docs/secrets guards (`check-*.py`), task worktree allocator and build folder ownership (`task-worktree.py`, `task_builds.py`), release/packaging scripts, plus `bootstrap-contract/`, `browser/`, `cloud/`, `delivery/`, `fixtures/`, and `windows-reliability/` |
| `skills/` | Bundled Coven skills and role-creation validators |
| `web/` | Static brand/token web assets |

## Navigating `crates/coven-cli/src/`

`coven-cli` exposes a library target (`src/lib.rs`) paired with a thin binary wrapper (`src/main.rs` -> `coven_cli::run()`). Unit tests live under `cargo test -p coven-cli --lib`, while standalone unit suites (`tests/harness_unit.rs`, `tests/automations_command_adoption_unit.rs`, `tests/automations_contract_conformance.rs`, `tests/automations_contract_unit.rs`, `tests/automations_definition_unit.rs`, `tests/automations_occurrences_unit.rs`, `tests/automations_release_upgrade_unit.rs`, `tests/automations_store_unit.rs`, `tests/automations_transition_events_unit.rs`, `tests/automations_transport_authority_unit.rs`) compile as separate integration test binaries against `coven_cli` so single-suite edits rebuild fast and macOS linkers stay below Apple `ld`'s 16 MiB `__eh_frame` section limit. The table maps each core area to its production entry point, extracted submodules, and test modules.

### Largest modules and where to look

| Area | Primary files | Production vs. tests & extracted submodules |
| --- | --- | --- |
| **CLI entry & dispatch** | `src/main.rs`, `src/lib.rs`, `src/runtime_compatibility.rs`, `src/help.rs`, `src/observe.rs`, `src/setup/`, `src/missions_cli.rs`, `src/familiar_cli.rs`, `src/host_cli.rs`, `src/eval_loop_cli.rs` | `main.rs` (3 lines) calls `coven_cli::run()`. `lib.rs` holds the module tree, Clap command definitions, and top-level dispatch (`#[cfg(test)]` starts near the last third). Setup flows live in `src/setup/`. |
| **Local HTTP-over-IPC API** | `src/api.rs`, `src/api/`, `src/api_routes.rs`, `src/api_response.rs`, `src/api_health.rs`, `src/control_plane.rs`, `src/main_session_routes.rs`, `src/reply_attribution_routes.rs` | `api.rs` (~2.7k lines) is the thin router, shared request/response types, and authority dispatch gate (`handle_request*` / `handle_daemon_request`). Route handlers live under `src/api/` (`sessions.rs`, `events.rs`, `familiars_ward.rs`, `threads_proposals.rs`, `threads_recovery.rs`, `travel_scheduler.rs`, `afs_routes.rs`, plus proposal preflight/documents/decision origins/revisions/apply intents, `owner_outcome_unknown.rs`, and `window_recovery.rs`). Unit tests live under `src/api/tests/`. |
| **Daemon lifecycle & transport** | `src/daemon.rs`, `src/daemon/`, `src/hub.rs`, `src/state_lock.rs`, `src/child_descriptors.rs` | `daemon.rs` (~1.8k lines) holds the Unix `serve_forever` accept loop, HTTP stream lifecycle/keep-alive dispatch, and owner-IPC connection proof. Submodules live under `src/daemon/` (`runtime.rs`, `lifecycle.rs`, `recovery.rs`, `http.rs`, `windows.rs`, `windows_pty_stop.rs`, `worker_pool.rs`, `etag_cache.rs`, `slots.rs`, `startup_failure.rs`). Unit tests live under `src/daemon/tests/`. |
| **SQLite persistence** | `src/store.rs`, `src/store/`, `src/durable_fs.rs`, `src/proposal_store.rs`, `src/proposal_store/` | `store.rs` (~1.4k lines) is the initialization facade, shared record types, and connection openers. Submodules live under `src/store/` (`schema.rs`, `pool.rs`, `registration.rs`, `sessions.rs`, `events.rs`, `handoffs.rs`, `maintenance.rs`, `travel_scheduler.rs`, `durability.rs`, `direct_owner.rs`). Unit tests live under `src/store/tests/`. |
| **Harness execution & budgets** | `src/harness.rs`, `src/harness_contract.rs`, `src/harness_models.rs`, `src/pty_runner.rs`, `src/pty_runner/`, `src/session_launch.rs`, `src/session_policy.rs`, `src/run_budget/`, `src/stream_json.rs`, `src/agy_stream.rs`, `src/engine*.rs` | Built-in Codex, Claude Code, and GitHub Copilot CLI adapters, opt-in recipes, PTY process supervision, finite run budgets, JSONL stream framing, and managed `coven-code` engine pinning/updates. |
| **Safety, Ward, Threads & Psyche** | `src/ward.rs`, `src/ward_*.rs`, `src/threads_gate.rs`, `src/threads_clock.rs`, `src/claude_policy.rs`, `src/claude_write_scope*.rs`, `src/claude_owner_grants.rs`, `src/adoption_resolution/`, `src/familiar_ledger.rs`, `src/familiar_issuer.rs`, `src/familiar_orders.rs`, `src/privacy.rs` | Project-root/cwd enforcement, Ward proposal/audit durability, Threads admission gate, Claude scoped-write policy, Psyche O4 adoption resolution, familiar embodiment bindings, and log/event redaction. |
| **Automations v1** | `src/automations/` (~143 files) | `definition.rs` / `rrule.rs` / `schedule.rs` (definitions & recurrence), `store.rs` / `occurrences.rs` / `runs.rs` / `runner.rs` (execution), `contract/` (protocol types & conformance verifier), `scoped_read/` / `trusted_authority.rs` / `trusted_launch.rs` / `authority_keys.rs` / `ed25519_trust.rs` / `owner_grants.rs` / `threads_decisions.rs` (Runtime Authority), `missions.rs` / `psyche_bridge.rs` (missions), `receipts.rs` / `delivery.rs` / `recovery.rs` / `explain.rs` / `*_cli.rs` (operator surfaces). |
| **Mobile pairing & gateway** | `src/mobile_memory/` (~86 files) | `identity.rs`, `enrollment.rs`, `pairing.rs`, `device.rs`, `grant.rs`, `assurance.rs`, `attestation.rs`, `passkey.rs`, `introduction.rs`, `recovery.rs`, `relay.rs`, `gateway/` (gateway runtime & relay workers), `transport/` (authenticated v2 Noise transport and storage). |
| **TUI surfaces** | `src/tui/` (~22 files), `src/theme.rs` | `tui/chat/` (opt-in native Rust TUI & workspace client), `tui/shell.rs` (interactive shell), `tui/sessions.rs` (session browser), `tui/cast/` (Cast front-door familiar), and `theme.rs` (color tokens & terminal mode rendering). |

## Verification & maintainer entry points

- **Fast inner loop:** `bash scripts/dev-verify.sh --quick`
- **Pre-PR gate:** `bash scripts/dev-verify.sh --pr` (see [dev-verification.md](../development/dev-verification.md))
- **Automations roadmap drift check:** `node docs/roadmaps/drift-check.mjs --strict`
- **Task worktree budget check:** `python3 scripts/task-worktree.py check`
