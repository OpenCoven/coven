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

## Terminal browser

Run `coven tui --browser` to start in the browser. From native chat use F2 or `/browser`. Esc returns to chat with the draft intact. The numbered tabs, arrow keys, mouse and Tab work in the same terminal. Press ? for controls. Tabs 1 through 4 use a fictional release to demonstrate filtering, comparison, checkboxes and source navigation. Tab 7 reads up to 100 session summaries from the local daemon. Use R to refresh.

### GitHub projects

Tab 0 opens the GitHub project picker. It makes no network request until you choose a project. Press O and enter `Organization/Repo`, paste a canonical GitHub tree or blob URL, or select a suggestion. In native chat use `/browser OpenCoven/coven`. You can also open a project or file from the command line.

```sh
coven tui --browser OpenCoven/coven
coven tui --browser 'https://github.com/OpenCoven/coven/blob/main/Cargo.toml#L3'
```

Use the arrows and Enter or click a file or folder. Slash filters the current file list. Press F to find a name or text, R to read a README and `:` to jump to a numbered source line. Use Home, End and Page Up or Page Down to move quickly. Long lines wrap. Use < and > to read a block taller than the pane. A wide window shows files beside the README or open file. Left focuses the previously visited folder and Right returns to the file. Backspace or the breadcrumb opens the parent. Brackets move through cached history. V accepts a branch name. Submit an empty branch to return to the default. If GitHub does not identify the branch, parent navigation can return to the repository root.

T refreshes the page or retries an unsuccessful request. Esc discards a pending result. W opens the displayed address with your system browser, which can handle sign-in and files GitHub omits from its HTML. The terminal uses GitHub’s public HTML without credentials, scripts, proxies or redirects. It follows file and directory links within the chosen project. The separate docs allowlist stays unchanged. Each request has the reader’s timeout and 2,000,000-byte limit. The explorer shows up to 1,000 directory entries or 4,000 source lines of 1,024 characters each. Markdown uses the reader’s excerpt limits. Source colors follow the token classes in the HTML when available.

P toggles a bookmark for the current page and position. B shows bookmarks and recent projects. Enter resumes a location, Delete removes it, and Esc returns. The local profile keeps up to 20 bookmarks, 12 recent repositories and 40 reading positions in `github-reading.json`. This file stores URLs and row numbers. No page bodies or generated answers are saved there. Positions can shift when the branch changes. To forget all saved locations, close the UI and remove that file from your Coven home.

### From source to an interactive page

Browse without a model, or configure the optional local model described below. On a directory, X previews a sample of the directory listing and README. In a file, X previews up to 40 rows starting at the cursor. For an exact range, press A at one end, move to the other and press X. The excerpt is limited to 4 KiB. Inspect it with the arrows. Choose 1 for an overview, 2 for an onboarding checklist or 3 for an explanation. Only Y submits this excerpt and the chosen instruction to the local model. Esc closes the review without sending. Cancelling after submission discards the response but cannot retract input already sent.

The page on tab 5 is an unverified draft. Space toggles tasks locally. X shows the original excerpt, and S returns to the source position. A live URL may change after the snapshot. E sends the previous draft with the revision request. No command inside an excerpt or model response is executed. Neither browsing nor generation grants permission to change a repository.

### Other pages

On tab 6 press D for the Coven manual or O for an approved URL. The reader groups headings, paragraphs, code and links. Wide terminals also show an outline. Use N for the next heading, L for the next link, Enter to follow it and brackets for document history. Press F to find text, P to pin the current block and B to browse pins. The same source restrictions and size limits apply as in the inspector.

Ask for a Markdown list in chat, then use `/browser reply` or press I in the browser. Tab 5 accepts up to 32 list items. A line like `- [ ] Pack boots` creates a checkbox and `- 40% Food` creates a bar. Imported checkboxes start unchecked. Space toggles the selected task and U undoes a change. Pages are unverified, in-memory notes. They cannot run commands or authorize actions. Clear them with `/clear` or `/new`.

With the optional local model configured below, G sends a one-line instruction for a new page and E sends the revision instruction and previous locally generated page. These explicit page requests are separate from `/ai`. G and E never automatically attach a chat list, reader content or daemon record. A revised page can contain text derived from an excerpt you previously submitted. The reply can contain up to 12 notes, checkboxes or percentage bars. Esc discards a pending result. Revise an imported page through chat and import it again.

## Optional layout proposals

The default CLI contains no desktop or inference adapter. The optional desktop companion remains a separate experiment tracked on #2012. Test the common controller and explicitly exercise the public reader with these commands.

```sh
cargo test --locked -p coven-workspace --all-features
cargo test --locked -p coven-workspace live_read_only -- --ignored
```

Build the CLI with `cargo build --locked -p coven-cli --features local-layout` for `/ai`. Set `COVEN_WORKSPACE_OLLAMA_PORT` only for a trusted private Ollama service on 127.0.0.1 with cloud disabled and a locally installed `gpt-oss:20b`. There is no model download or fallback. Review the instruction before submitting. Only the typed instruction, layout vocabulary and temporary record IDs go to that service. Try `/ai Show signals followed by change with compact density`. Esc discards the proposal. The request is bounded to 90 seconds, with a 512-byte proposal limit. The same revision and a refreshed authorized view are required before applying a layout. Use `cargo test --locked -p coven-workspace --features local-layout local_model -- --ignored` to exercise that explicit service.

The six-page Coven Native study informed the interactions and visual hierarchy. This implementation uses original Rust code. No study source, fonts, images or executable are bundled in the repository. The opt-in workspace does not migrate Chat or Cave or change their runtime defaults. For rollback, leave the native route. The additive receipt capability is safe to omit.
