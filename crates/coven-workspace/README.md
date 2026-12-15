# `coven-workspace`

Read-only familiar workspace model for the native Coven TUI and optional GPUI
companion (`#2012`, `#1994`).

> A workspace transcript is an index into the Coven daemon, never a source of
> quoted text, runtime authority, or proof of execution.

## What lives here

- `src/lib.rs` — `Scope`, `Target`, and daemon client bindings over
  `coven-client` (`coven.reply_attribution.v1`).
- `src/review.rs` — scoped review snapshots and attributed record inspection.
- `src/reader.rs` — allowlisted public document reading and pinned excerpts.
- `src/board.rs`, `src/board/local.rs` — workspace board state and optional
  `local-layout` feature support.
- `src/view.rs` — workspace view projections.

## References

- Native workspace guide: [docs/development/native-workspace.md](../../docs/development/native-workspace.md)
- Codebase map: [docs/architecture/codebase-map.md](../../docs/architecture/codebase-map.md)
