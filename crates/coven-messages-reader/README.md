# Scoped Messages reader

This private Rust library implements the synthetic reader for [#2006](https://github.com/OpenCoven/coven/issues/2006). It has no live Messages adapter, filesystem access, network listener, daemon action, logging or persistent index. The source is an in-memory fixture. Keep live access disabled.

## Calling the reader

Create a fresh `Reader::new(SyntheticSource)` per accepted connection. The host owns acceptance of the peer and native view. Pass a typed `Request` to `prepare` or JSON bytes to `prepare_json`. Both complete the operation and return a single-use `Pending` value. The value exposes no results until `enqueue` rechecks the reader state.

Call `pending.enqueue(|reply| ...)` at the actual reply boundary. Serialize and enqueue synchronously inside that callback. It holds the same lock as selection changes, close, source changes and invalidation. Do not reenter the reader, block on transport completion, log the reply or forward it to a separate worker for a later enqueue decision. A control operation changes state during preparation. Its acknowledgment is safe to send immediately through its own pending reply.

On interruption or disconnect, call `invalidate()` before acknowledging the change and clear client results and previews. The reader is then permanently retired. Use a new reader on reconnect. `revoke_access()` retires the reader in the same way for synthetic access loss. Neither control is exposed on the request surface.

## JSON contract

Both directions use a JSON object with a string `op`. Additional request fields are rejected. Handles and revisions are opaque UUID strings. They have meaning only within the reader and scope that issued them.

| Request op | Required fields | Reply op | Reply fields |
| --- | --- | --- | --- |
| `open` | none | `opened` | `view` |
| `listConversations` | `view` | `conversations` | `conversations` array of `conversation`, `label` pairs |
| `select` | `view`, `conversation` | `selected` | `selection` |
| `search` | `view`, `selection`, `query` | `results` | `rows` array |
| `revalidate` | `view`, `selection`, `revision` | `current` | `row` |
| `close` | `view` | `closed` | none |

A row has `text`, `sentAtMs` (signed milliseconds since the Unix epoch) and `revision`. A refusal has only `op: "error"` and a `code` of `invalidRequest`, `invalidView`, `invalidConversation`, `invalidSelection`, `invalidRevision`, `blankQuery`, `accessRevoked`, `staleRead` or `unavailable`. A stale completed read queues no rows or labels.

- Opening replaces the previous view. Listing refreshes the conversation handles. Each selection replaces its predecessor, even when reselecting the same conversation.
- Search rejects blank or all-whitespace queries. It matches a case-sensitive literal substring after NFC normalization of both operands and returns the original text. It keeps up to 25 matches, newest first, with stable source order for timestamp ties.
- Result revisions belong to the latest search in the selection. Revalidation rereads the selected source row. A source change invalidates all previous revisions, including edits that restore old text. Use `change_fixture` for synthetic edits, withdrawals and removals. These controls are unavailable to request callers.
- A subsequent open, listing, selection, search, close or source change supersedes pending replies. Revocation and invalidation return only the fixed access error.

## Qualification

```sh
cargo test --locked -p coven-messages-reader
```

The tests exercise scoped reads and hold completed replies until an independent control thread acknowledges a change. They establish reader behavior only. OpenCoven/coven-cave#6982 owns the native host, accepted connection, signing and XPC service. OpenCoven/coven-cave#6983 owns installed transport qualification. No installed candidate, caller identity, macOS permission or live data access is established by these tests.
