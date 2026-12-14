# `coven-afs`

Native OpenCoven agent filesystem: an AgentFS SPEC v0.4-compatible SQLite
storage layer with copy-on-write overlay semantics.

## What lives here

- `src/fs.rs`, `src/ino.rs`, `src/diff.rs` — SQLite virtual filesystem
  (`fs_inode`, `fs_dentry`, `fs_data`), whiteouts, copy-up, and overlay diffing.
- `src/overlay.rs` — `OverlayFs` layering a writable delta database over a
  read-only base database with `fs_origin` inode-cache preservation.
- `src/audit.rs`, `src/kv.rs` — append-only `tool_calls` audit log and JSON
  `kv_store`.
- `src/nfs.rs` (optional `mount` feature) — experimental loopback-only NFSv3
  validation export with authenticated file handles and rotatable gate token.

## References

- Design rationale: [specs/coven-agent-fs/RESEARCH.md](../../specs/coven-agent-fs/RESEARCH.md)
- Codebase map: [docs/architecture/codebase-map.md](../../docs/architecture/codebase-map.md)
