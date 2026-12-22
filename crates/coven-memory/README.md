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

## Comparing an approved source with an archival copy

A local owner can check whether an archival snapshot covers the historical windows of one source. The comparison reads two private directories on Unix. It never opens the normal memory database or vector index, initializes an embedding model, follows a recorded path or changes recall.

```sh
coven-memory compare --owner ./review --copy ./offline
```

Prepare the inputs separately. Only a trusted operator who is allowed to read the entire disposable snapshot should run this command. The local owner is the real and effective operating-system user. Other programs running under that same account share this trust boundary. Do not expose the command as a service to other principals or treat a review file supplied by an untrusted party as approval.

1. Create two distinct owner-only directories with mode `0700`. Put a consistent standalone copy of the existing archival database in `offline/snapshot.sqlite3`. Use SQLite’s `VACUUM INTO` on an authorized disposable backup. A file copied from an active WAL database can omit committed changes. The reader requires a complete rollback-journal image of at most 16 MiB without sidecars.
2. Put the current UTF-8 source bytes in `review/current.txt` (at most 64 KiB). Identify the approved familiar and the exact path string used when the file was ingested. These are literal selectors. No filesystem lookup uses the stored path.
3. Write the owner’s selection to `review/scope.json` (at most 8 KiB) using only the fields below. Replace both placeholders with the approved lowercase SHA-256 digests of the complete files. Use the UID returned by `id -u`. Keep all three inputs private with mode `0600` and no additional hard links. The reader refuses symlinks at the directory and file entries.

```json
{
  "ownerUid": 501,
  "familiar": "alpha",
  "recordedPath": "notes/compatibility.md",
  "snapshotSha256": "<digest of snapshot.sqlite3>",
  "currentSha256": "<digest of current.txt>"
}
```

The reader checks the owner and both digests before evaluating the familiar and source together in an in-memory, read-only copy. Up to 512 selected rows are allowed. It rejects malformed selected records, unsupported schemas, empty sources, ambiguous file inputs and the global `--db` or `--index` overrides. Platforms without the Unix owner checks refuse the operation.

The JSON result includes only the selected record count, comparison counts and uncertainty labels. The original ingester stores trimmed windows of 400 Unicode scalar values at offsets advancing by 320 scalar values. For each current window, `matching` and `different` compare against one historical row at that offset. `missing` indicates no selected row. `ambiguous` indicates multiple rows at the same offset, even when their text is identical. `archivedOnly` counts selected rows outside today’s windows.

The original ingester can skip a chunk when another origin already contains the same text. Missing coverage cannot establish that a source was unused. A match cannot establish exact file identity, recency, approval, dependency or the absence of a correction. Provenance remains `legacy`, with revision and privacy `unknown`. Treat conflicting or incomplete history as a reason to check the original source. To roll back, stop using the comparison. The command creates no persistent projection.

## References

- Codebase map: [docs/architecture/codebase-map.md](../../docs/architecture/codebase-map.md)
