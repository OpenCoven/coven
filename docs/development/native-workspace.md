---
title: "Native reply inspection"
summary: "Run and qualify the Rust workspace over the local daemon."
source_adjacent_reason: "Describes the in-tree interaction model, its opt-in build targets, negotiated contracts and test boundaries."
---

# Native reply inspection

Use `coven tui --native` with a running local daemon. In chat, use `/sessions` and `/attach <id>` to reopen a conversation. Press Ctrl+G to inspect the latest marked assistant output while keeping the current draft. The empty composer also accepts `/workspace`. Left and right move between replies, R refreshes, Ctrl+C stops the active turn, Esc backs out and Ctrl+G returns directly to chat. No command in the inspector accepts a handoff or writes a file.

The daemon must advertise `coven.reply_attribution.v1`. An older daemon leaves the transcript available without verified attribution. The workspace verifies the selected event against the session, conversation and harness. It quotes only a self-contained Codex assistant segment or Claude assistant text envelope. A launch binding cannot establish sign-in. A completed session only proves its own observed exit. No action claim, a missing receipt and an unsuccessful execution have distinct meanings.

## Review

Press 1 for Handoff, 2 for Change, 3 for Signals and 4 for Sources. Use the arrows to select a record and Enter to read it. At 106 × 24 the list and detail share the screen. On a smaller terminal Enter moves to the detail and Esc returns. Use Page Up and Page Down to scroll.

Handoff shows proposed context, generation, source event cursor and excluded grants. Reviewing an offer does not transfer it. Change shows up to two bound AgentFS deltas with four files each. Check the delta and provenance revision on each write receipt. Older daemons without `afsCommitReceipt` cannot verify the write. Use `/decision <proposal-id>` for a separate decision from the familiar’s Ward audit. A matching familiar or proposal alone establishes no relationship to the file, session or commit.

Layout commands are scoped to review. Try `/compare context and receipt`, `/add diff`, `/put signals first`, `/unresolved`, `/compact`, `/pick 01 02` or `/reset`. U or `/undo` restores the previous layout and selection over current evidence. When numbered records change during input, retry against the new list.

## Reading

Press Enter again on a detail to read local excerpts. Use O or `/open https://docs.rs/gpui/latest/gpui/` to request an external source explicitly. F or `/find Window` searches loaded text. Up and Down move by excerpt. Enter follows the selected eligible link. Brackets navigate history. P pins an excerpt, B toggles pins and X removes a selected pin. Esc discards a pending result. The worker may finish independently. Each view keeps at most 24 pages and 24 pins in memory. Scope changes and lost authorization clear prior access.

External content is untrusted. The reader uses query-free HTTPS on docs.rs, gpui.rs, ratatui.rs, docs.opencoven.ai and the five GitHub repository roots in `reader.rs`. It refuses redirects and proxy inheritance, executes no scripts and submits no forms. There is a four-second connection timeout and a ten-second request timeout. HTML input is limited to 2,000,000 bytes and the display to 350 excerpts of 260 characters each. Truncated pages can omit matches. Reading or pinning never submits text for inference.

## Optional layout proposals

The default CLI contains no desktop or inference adapter. The optional desktop companion remains a separate experiment tracked on #2012. Test the common controller and explicitly exercise the public reader with these commands.

```sh
cargo test --locked -p coven-workspace --all-features
cargo test --locked -p coven-workspace live_read_only -- --ignored
```

Build the CLI with `cargo build --locked -p coven-cli --features local-layout` for `/ai`. Set `COVEN_WORKSPACE_OLLAMA_PORT` only for a trusted private Ollama service on 127.0.0.1 with cloud disabled and a locally installed `gpt-oss:20b`. There is no model download or fallback. Review the instruction before submitting. Only the typed instruction, layout vocabulary and temporary record IDs go to that service. Try `/ai Show signals followed by change with compact density`. Esc discards the proposal. The request is bounded to 90 seconds, with a 512-byte proposal limit. The same revision and a refreshed authorized view are required before applying a layout. Use `cargo test --locked -p coven-workspace --features local-layout local_model -- --ignored` to exercise that explicit service.

The six-page Coven Native study informed the interactions and visual hierarchy. This implementation uses original Rust code. No study source, fonts, images or executable are bundled in the repository. The opt-in workspace does not migrate Chat or Cave or change their runtime defaults. For rollback, leave the native route. The additive receipt capability is safe to omit.
