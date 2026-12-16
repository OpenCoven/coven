# `coven-memory`

Archival memory layer for Coven familiars combining local air-gapped embeddings
(`fastembed` with `nomic-embed-text-v1.5`), compressed ANN search (`turbovec`
`IdMapIndex`), and SQLite document metadata storage.

## What lives here

- `src/lib.rs` — `MemoryDoc`, default `~/.coven/memory/` path helpers, and
  module exports.
- `src/db.rs`, `src/fs_security.rs` — SQLite metadata store, staleness hashes,
  and storage permission hardening.
- `src/embed.rs`, `src/index.rs` — local embedding generation and TurboVec
  vector index management.
- `src/ingest.rs`, `src/promotion.rs`, `src/rebuild.rs` — chunk ingestion,
  memory promotion, and index rebuild flows.
- `src/main.rs` — standalone `coven-memory` CLI binary.

## References

- Codebase map: [docs/architecture/codebase-map.md](../../docs/architecture/codebase-map.md)
