# `coven-cli`

Main Rust binary (`coven`) and authority layer for OpenCoven.

## What lives here

- **CLI & TUI:** `src/main.rs`, `src/observe.rs`, `src/setup/`, `src/tui/`,
  `src/theme.rs`.
- **Daemon & local IPC API (`coven.daemon.v1`):** `src/daemon.rs`, `src/api.rs`,
  `src/api/`, `src/api_routes.rs`, `src/api_response.rs`, `src/control_plane.rs`.
- **Persistence:** `src/store.rs`, `src/store/`, `src/proposal_store.rs`,
  `src/durable_fs.rs`.
- **Harness adapters & budgets:** `src/harness.rs`, `src/pty_runner.rs`,
  `src/session_launch.rs`, `src/run_budget/`, `src/stream_json.rs`,
  `src/engine*.rs`.
- **Safety, Ward, Threads & Psyche:** `src/ward.rs`, `src/threads_gate.rs`,
  `src/claude_policy.rs`, `src/claude_write_scope*.rs`,
  `src/adoption_resolution/`, `src/familiar_*.rs`.
- **Automations v1:** `src/automations/`.
- **Mobile pairing & gateway:** `src/mobile_memory/`.

## References

- Codebase map: [docs/architecture/codebase-map.md](../../docs/architecture/codebase-map.md)
- Architecture: [docs/ARCHITECTURE.md](../../docs/ARCHITECTURE.md)
- API contract: [docs/API-CONTRACT.md](../../docs/API-CONTRACT.md)
- Verification guide: [docs/development/dev-verification.md](../../docs/development/dev-verification.md)
