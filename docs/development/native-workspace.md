---
title: "Native reply inspection"
summary: "Run and qualify the Rust workspace over the local daemon."
source_adjacent_reason: "Describes the in-tree interaction model, its opt-in build targets, negotiated contracts and test boundaries."
---

# Native reply inspection

Start `coven tui --native` from your project directory. The status line shows the harness, connection or reply state and, when space permits, the project. Type a message and press Enter. Alt+H opens the harness picker. Tab focuses the composer controls unless it completes a slash suggestion. Cycle with Tab, Shift+Tab, or Left and Right. Enter or Space activates the focused tool. Esc returns to the draft. Shift+Tab from the draft still reaches visible activity. F2 opens GitHub. F3 and `/sessions` open the same four views. Use 1 for Sessions, 2 for Connections, 3 for Familiars and 4 for Chats.

At 128 columns and 32 rows or larger, Review puts those four views in a Workspace sidebar. Click the sidebar icon or press F6 to hide or restore it. Smaller panes keep the numbered tabs. Press period for the view menu, slash to filter the current list, or F8 to focus on a record. F2 returns to chat without discarding the draft.

Open `/connections` to see each configured harness with its provider and account setup. Installed tools come first. Press / to filter by tool, provider or status, Enter to inspect, R to refresh and → to visit the latest listed session for that harness when available. Use ← to return. The older `/providers`, `/accounts` and `/harnesses` commands open the same view. Installation means the executable was found locally. The inspector never checks credentials, contacts a provider or runs a setup command. Use Alt+H in chat to choose a harness.

The chat rail lists conversations in the current working directory. The heading shows the folder name and the path below it shows the end of long paths. Click a conversation to load its history. Right-click for the session menu. F6 toggles the rail or opens a drawer on smaller screens. Use F3 to browse sessions across projects and F8 for settings. Use Shift+F7 to switch between mouse controls and terminal selection. Use Alt+N to start a new conversation when the draft is empty and the chat is idle.

Press F5 to open Chat tools, then use 1–4 or the arrow keys and Enter to select a familiar, attach a project file, select a model and harness, or dictate into an empty draft. Warp and CastCodes use inline PNGs for familiar portraits and composer controls. On these hosts the hovered image temporarily becomes a clickable label because the host intercepts clicks on images. Repeat Alt+F, Alt+A, Alt+H or F5 to dismiss its picker. Esc or Alt+D cancels dictation.

Alt+F selects a visual profile for future responses. This changes the portrait and accent, without changing the account, permissions or harness. Kitty and iTerm-compatible terminals can display the bundled portraits and CLI logos for Codex, Claude Code, Copilot CLI and Antigravity. Kitty graphics layer the supplied panel artwork behind live terminal text. The composer stretches its middle sections so corners keep their shape as the draft grows. Inline iTerm images sit inside a cell-drawn outline. Text-only panes and multiplexers get character portraits and compact symbols. Use `COVEN_TUI_GRAPHICS=cells` to force text. Alt+M changes the signal pattern. F9 toggles focus. Press F1 for shortcuts or Ctrl+K for the full list.

Alt+A stages a project-relative file path. Alt+P previews the reference. The local thumbnail stays on this machine. The chat receives a path description. Regular files up to 4 MiB are supported. Hidden paths, links and changes since staging are rejected. Editing the draft while the file is being checked cancels submission. Alt+D can start a trusted executable specified by absolute path in `COVEN_TUI_DICTATE`. Dictation inserts an editable draft. Press Esc to cancel.

Chat, session review and GitHub use the full terminal width. A single line above the composer summarizes recent commands, tests, edits or blocked actions. Click the summary to inspect the highlighted record. Click the activity shortcut or press Shift+Tab to browse, then use the arrows and press Enter to inspect a record. Esc returns focus to the draft. Narrow panes show one record at a time. Reports remain unverified even when a command appears successful. A local work approval records your decision separately. Inspecting activity never runs a command or sends the draft.

Press F4 or type `/background` in chat to preview Psyche, Tiara, Grimoire, Castle, Moth, Familiar, Circle, Raven and Portal. Use the arrow keys or scroll wheel to browse, Enter to save to this profile, or Esc to cancel. Tiara is the default. The gallery also supports no artwork and monochrome or duochrome palettes. Use Up and Down to cycle through Off, Magma and Silk. Motion defaults to Off. Profiles that used Stars, Ripple or Aurora reopen with motion off and retain their other preferences. The chosen scene appears on the welcome screen and above the GitHub picker when space permits. The drifting light is generated locally and carries no session data. Motion pauses while you type, search or read content, and when a terminal reports focus loss. Set `COVEN_REDUCE_MOTION=1` to freeze the scene or `NO_COLOR=1` for plain output.

Native chat selects Claude Code when available. Its process stays connected between turns until you close the chat or end the session. The client requests `streamText` on Claude and Antigravity stream launches. Compatible daemons record incremental text alongside ordinary output. The composer shows up to 64 KiB of provisional text and replaces it with the completed message. Older daemons may deliver whole text blocks. Codex and Copilot CLI launch another process to resume each thread. Check the selected agent before sending.

To use [Google Antigravity](../harnesses/antigravity-cli.md), sign in through the official `agy` CLI and run `coven adapter install agy` in the same Coven profile as the daemon. Open chat, press Alt+H and select Antigravity, or type `/agent agy`. Messages use one live process until you stop it, start a new chat or quit. F3 can draft a follow-up only while that exact process is still connected here. After exit, you can review the record and begin a fresh conversation.

Antigravity remains experimental. Ordinary chat requires a compatible local daemon and the adapter’s session-only rules denying file writes and shell commands. An approved `/work` edit runs separately and keeps the command denial. The restriction does not establish isolation for browser, MCP or other tools. Chat shows tool failures independently of the final answer. The default behavior of `coven run agy` is broader.

You can type while a reply arrives. Enter during generation leaves the draft in place. Press Enter after the reply finishes to send it. Esc clears a draft first, then stops an active reply. Ctrl+D exits chat. Use `/help` for additional commands.

In chat, use `/sessions` and `/attach <id>` to reopen a conversation. Press Ctrl+G to inspect the latest marked assistant output while keeping the current draft. The empty composer also accepts `/workspace`. Left and right move between replies, R refreshes, Ctrl+C stops the active turn, Esc backs out and Ctrl+G returns directly to chat. No command in the inspector accepts a handoff or writes a file.

The daemon must advertise `coven.reply_attribution.v1`. An older daemon leaves the transcript available without verified attribution. The workspace verifies the selected event against the session, conversation and harness. It quotes only a self-contained Codex assistant segment or Claude assistant text envelope. A launch binding cannot establish sign-in. A completed session only proves its own observed exit. No action claim, a missing receipt and an unsuccessful execution have distinct meanings.

## Review

Press 1 for Handoff, 2 for Change, 3 for Signals and 4 for Sources. Use the arrows to select a record and Enter to read it. At 106 × 24 the list and detail share the screen. On a smaller terminal Enter moves to the detail and Esc returns. Use Page Up and Page Down to scroll.

Handoff shows proposed context, generation, source event cursor and excluded grants. Reviewing an offer does not transfer it. Change shows up to two bound AgentFS deltas with four files each. Check the delta and provenance revision on each write receipt. Older daemons without `afsCommitReceipt` cannot verify the write. Use `/decision <proposal-id>` for a separate decision from the familiar’s Ward audit. A matching familiar or proposal alone establishes no relationship to the file, session or commit.

Layout commands are scoped to review. Try `/compare context and receipt`, `/add diff`, `/put signals first`, `/unresolved`, `/compact`, `/pick 01 02` or `/reset`. U or `/undo` restores the previous layout and selection over current evidence. When numbered records change during input, retry against the new list.

## Reading

Press Enter again on a detail to read local excerpts. Use O or `/open https://docs.rs/gpui/latest/gpui/` to request an external source explicitly. F or `/find Window` searches loaded text. Up and Down move by excerpt. Enter follows the selected eligible link. Brackets navigate history. P pins an excerpt, B toggles pins and X removes a selected pin. Esc discards a pending result. The worker may finish independently. Each view keeps at most 24 pages and 24 pins in memory. Scope changes and lost authorization clear prior access.

External content is untrusted. The reader uses query-free HTTPS on docs.rs, gpui.rs, ratatui.rs, docs.opencoven.ai and the five GitHub repository roots in `reader.rs`. It refuses redirects and proxy inheritance, executes no scripts and submits no forms. There is a four-second connection timeout and a ten-second request timeout. HTML input is limited to 2,000,000 bytes and the display to 350 excerpts of 260 characters each. Truncated pages can omit matches. Reading or pinning never submits text for inference.

## Terminal browser

Run `coven tui --browser` or press F2 in native chat. Esc returns to the previous view and preserves the draft. Use Tab or the numbers to switch tabs. Press the period key or click Menu to choose another page. Press ? for help. At 32 × 12 and above, narrow windows stack the list and detail. Enter expands a detail, arrows or the wheel scroll it, and Esc collapses it. The release sample is available separately on 9.

### Read a diff

In F2 GitHub, select a PR or commit and press `d`. Use `s` for split or unified, `p` and `n` for hunks, and `[` and `]` for files. Press `f` to find exact text in the current patch, or `/` to filter filenames. Click a file checkbox or press `x` to mark it viewed locally. A new comparison or a successful refresh clears these marks. Nothing is sent to GitHub.

In F3 Review, open Changes and expand a patch with Enter. Press `v` to change the layout, `[` and `]` to step through hunks and `s` to compare the local source. The harness report and any associated receipt keep their original attribution.

Both views adapt [Codiff’s terminal renderer](https://github.com/nkzw-tech/codiff) at `2d57f4c001d8`. At 96 available columns, before and after appear side by side. Below 56 columns, the viewer keeps one wrapped column. Underlining marks the words that changed in similar lines. Large or substantially rewritten lines retain the line marks alone.

### Inspect a session

In chat, press F3 and choose a session to inspect its review. The overview focuses on your request, reply and any reported issues. Select Evidence for process receipts and session identifiers. A Claude or Antigravity result marked unverified links to its recorded output and cannot serve as an attributed reply. Chat also accepts `/browser review`. Return to Sessions and press Enter to inspect another daemon session. The list shows up to 100 sessions. Inspecting a session leaves chat and any unsent draft alone. Ctrl+C cancels a pending read first and otherwise stops the active chat session, even when inspecting a different session.

The selected review follows new daemon events while its tab is visible. The reader checks running sessions about every 600 ms and idle streams every two seconds. It loads up to 2,048 events per request cycle, then continues from the cursor. A quiet cycle reuses the rendered review. Exit and kill records stop live polling. R reloads from the beginning through the normal local daemon client. After a connection failure the reader retries up to three times. A changed identity or archive invalidates the review.

| Key | View | What to look for |
| --- | --- | --- |
| 1 | Overview | The latest command needing attention, request, harness, project, reply and outstanding questions. Enter jumps from a summary to its records. |
| 2 | Changes | Reported edits are sorted by path. The list shows filenames first and the patch header counts visible excerpt additions and deletions. N and P move between files. Brackets cycle through text hunks and the full excerpt. Enter expands the patch. A jumps to a reported edit’s event in recent activity. D looks up a Ward proposal by ID. |
| 3 | Activity | Up to 128 recent entries plus retained references, newest first. Adjacent Claude and Antigravity text fragments can share an entry. Read the reply above its source IDs. Long excerpts are shortened. Stay at the top to follow new events or select an older event to hold your place. |
| 4 | Evidence | Commands needing attention appear first. Inspect test reports, handoff, signals, reply provenance, daemon exit code or kill event. A process exit alone cannot prove that a check passed or a file was written. |

### Investigate a check

When a session reports commands, Overview highlights the latest one that needs attention. Enter opens the corresponding record in Evidence. Press 4 to browse the latest 24 command reports, including earlier failures after a successful retry. Missing, incomplete and unsupported reports give no assurance about the outcome. A failing test and a successful daemon exit can both be accurate. The exit describes the harness process.

- C opens the command event. A opens the paired result or the original request when no result is available. The left arrow returns to the report. An event can contain several messages or only part of a message.
- S opens a local snapshot at a supported diagnostic location using the same project and file restrictions as the diff viewer. The checkout can change after a command runs. F drafts a question using the event number and, when available, the selected source location. The suggested text excludes command output.
- A permission denial reported by the harness describes a blocked request. The terminal also remembers its own explicit one-turn work confirmation until the review resets. The confirmation refers to the exact launch and grants no further access.

The view recognizes Codex terminal shell reports for this project, paired Claude Code Bash requests and results, and the Copilot CLI shell denial format. It recognizes selected Rust, Python unittest and pytest summaries in paired output. Harness reports and locations remain unverified. Plain assistant prose, a missing summary and an exit code alone cannot establish a test result. Large output, split records and new harness formats can leave gaps. Inspect Activity for the recorded excerpts.

### Compare reported edits

The review separates harness reports from AgentFS records. It recognizes completed Codex text patches and matching Claude Code Edit or Write calls and results. It keeps the latest supported report for up to 24 paths per session. Reports are unverified, including when a reply is selected. Shell commands, edits made by other processes, binary changes, oversized frames and unsupported paths can be missing. Activity helps explain missing reports. A dirty working tree alone never attributes a change to an agent.

Press S on a file to read a snapshot from this terminal’s project. Brackets move between hunks, arrows scroll, and S returns to the diff. Comparison uses the reported Git blob ID or the after text reconstructed from a matching tool result. Matching bytes establish agreement with the report only. Later edits can make the line numbers stale. Source reads require an explicit keypress, a matching project and a regular UTF-8 file of at most 512 KiB. Hidden paths, symlinks and multiply linked files are excluded. No source is sent to a model by this action.

AgentFS retains the inspector’s session binding checks and limits of two deltas and four files per delta. Press A on a bound diff to find its write receipt. A write receipt names the recorded commit. A Ward decision belongs to its proposal and establishes no session link. Missing or stale evidence stays visible. If a selected reply cannot be matched on replay, refresh or reopen the session.

### Start work and follow up

For a live trial, open native chat in a disposable Git project with Codex available. Enter `/work use apply_patch to add a short README.md`. Review the project and requested access. If Cast asks for confirmation, accepting takes you to a separate access prompt. Type `work` to authorize one Codex workspace-write turn, or press Esc to cancel. This policy permits commands and edits without individual prompts. Temporary directories and network access may be available. The request adds no extra directories and permits no escalation. An incompatible daemon cannot launch that turn. The reply appears in chat. Press F3 to inspect the run. Ordinary chat keeps its existing launch policy.

Press F on a review after the reply settles to draft a question in its original chat. Changes can include the selected filename and hunk line in the draft. Ctrl+U clears the suggested wording, Esc discards the draft, and Enter sends it after rechecking the session and conversation. Follow-ups never carry a one-turn write grant. The project’s conversation file retains up to 32 session-to-thread bindings created by native chat. Attached sessions, a different project, a changed thread and an existing draft prevent redirection. Use `/clear` or `/new` to forget those bindings.

T makes a local follow-up checklist from a verified review or from a session with command reports. A session-only checklist does not establish reply attribution. Select a file, command or process task and press A to recheck the session and locate the matching evidence. The page stores a task caption and fingerprint, and the client rebuilds destinations from the current records. A changed or missing record cannot redirect the task. General reminders have no event link. I imports a compatible completed reply from that review. S on either page requests the original session and validates the reference again. A page can outlive its source. Its checkboxes never change execution, decisions or receipts.

### Resize regression check

On macOS, review a completed session with a reported file edit in a 118 × 32 terminal. Resize to 208 × 48 and immediately press S once. The file should appear without a second key. Press S again to return. When automating with a pseudo-terminal, resize before draining the last diff redraw and submit the first S during the wide redraw. Repeat at narrow sizes down to 32 × 12. Check for a restored terminal on exit.

### GitHub projects

F2 opens the GitHub picker. Inside a Git checkout, including a nested folder or linked worktree, the picker shows only the repository named by the local GitHub origin. Otherwise it offers OpenCoven/coven, OpenCoven/coven-code and OpenCoven/coven-docs. Opening the picker makes no network request. A sandboxed preview launcher can pass its original absolute folder in `COVEN_TUI_GITHUB_DIR` for repository discovery only. Chat and source access still use the actual working directory.

Press / or O to search by name or open `owner/repo` directly. You can also paste a GitHub repository, tree or blob URL. Only Enter submits typed or pasted text. A name search requests up to ten public matches from GitHub’s repository search API without credentials. Press Esc to cancel or return from results. Use the arrows and Enter or click a row to open a repository. In native chat use `/browser OpenCoven/coven`. You can also open a project or file from the command line.

```sh
coven tui --browser OpenCoven/coven
coven tui --browser 'https://github.com/OpenCoven/coven/blob/main/Cargo.toml#L3'
```

Use the arrows and Enter or click a file or folder. Slash filters the current file list. Press F to find a name or text, R to read a README and `:` to jump to a numbered source line. Use Home, End and Page Up or Page Down to move quickly. Long lines wrap. Use < and > to read a block taller than the pane. A wide window shows files beside the README or open file. Left focuses the previously visited folder and Right returns to the file. Backspace or the breadcrumb opens the parent. Brackets move through cached history. V accepts a branch name. Submit an empty branch to return to the default. If GitHub does not identify the branch, parent navigation can return to the repository root.

T refreshes the page or retries an unsuccessful request. Esc discards a pending result. W opens the displayed address with your system browser, which can handle sign-in and files GitHub omits from its HTML. The terminal uses GitHub’s public HTML without credentials, scripts, proxies or redirects. It follows file and directory links within the chosen project. The separate docs allowlist stays unchanged. Each request has the reader’s timeout and 2,000,000-byte limit. The explorer shows up to 1,000 directory entries or 4,000 source lines of 1,024 characters each. Markdown uses the reader’s excerpt limits. Source colors follow the token classes in the HTML when available.

P toggles a bookmark for the current page and position. B shows bookmarks and recent projects. Enter resumes a location, Delete removes it, and Esc returns. The local profile keeps up to 20 bookmarks, 12 recent repositories and 40 reading positions in `github-reading.json`. This file stores URLs and row numbers. No page bodies or generated answers are saved there. Positions can shift when the branch changes. To forget all saved locations, close the UI and remove that file from your Coven home.

### Saved GitHub excerpts

The page creator and local revision commands are unavailable. In a previously saved page, X shows its original excerpt and S returns to the source position. A live URL may have changed since the snapshot.

### Other pages

On tab 6 press D for the Coven manual or O for an approved URL. The reader groups headings, paragraphs, code and links. Wide terminals also show an outline. Use N for the next heading, L for the next link, Enter to follow it and brackets for document history. Press F to find text, P to pin the current block and B to browse pins. The same source restrictions and size limits apply as in the inspector.

Ask for a Markdown list in chat, then use `/browser reply` or press I in the browser. Tab 5 accepts up to 32 list items. A line like `- [ ] Pack boots` creates a checkbox and `- 40% Food` creates a bar. Imported checkboxes start unchecked. Space toggles the selected task and U undoes a change. Imported pages are unverified local notes. They cannot run commands or authorize actions.

### Keep or forget a page

Press L for project pages, or use tab 5 and B. L in Docs retains its link shortcut. Arrows and Enter open a page. Brackets cycle pages except on a diff, where they select hunks. Left and Right revisit locations. P saves the current page including its original GitHub excerpt or session reference. M renames it. Use Z or Delete and type `forget` to remove it. GitHub browsing history has its own controls.

The library accepts 24 open pages including up to 12 explicitly saved pages. Saved changes and reading positions are written on navigation or clean exit. Drafts can be discarded by a conversation reset or exit. Saved pages survive both. Files are local plaintext under the selected Coven home, scoped by a hash of the canonical project path. Treat them like the source material. The 1 MiB library uses a private temporary file and atomic replacement. Close competing clients and reopen before saving after a conflict. If the file is invalid, the client leaves it untouched. To clear an entire library, close clients and remove only its `terminal-pages-<project hash>.json`. A previous CLI that lacks this feature ignores the library.

### Propose an interactive layout

Use I on a completed assistant message containing a single JSON object or a fenced `coven-page` block. The following example creates a jump and a local task.

```json
{
  "version": 1,
  "page": {
    "title": "First review",
    "rows": [
      {"id":"jump","kind":"link","label":"Read the checklist","detail":"verify"},
      {"id":"verify","kind":"task","label":"Verify the change","detail":"Check the diff and receipt separately."}
    ]
  }
}
```

Each row needs a unique ASCII ID of up to 64 letters, digits, dots, underscores or hyphens. A link names another row in the same page. Use `heading`, `note`, `group`, `task`, `chart`, `table`, `tree`, `source`, `code`, `diff`, `event`, `card` and `link` or a progress value such as `{"percent":40}` for the kind. Chart detail contains up to 64 space-separated integers from 0 to 100. Tables use pipe-separated columns with a header. Use a filename as the code label for highlighting. The renderer treats all fields as untrusted data, including cards and source labels. Unknown fields, invalid links, unsupported versions, oversized input and malformed rows leave the previous page intact. Limits are 64 KiB of input, 64 rows, 48 KiB across row strings and 8 KiB per detail.

## Optional layout proposals

The default CLI contains no desktop or inference adapter. The optional desktop companion remains a separate experiment tracked on #2012. Test the common controller and explicitly exercise the public reader with these commands.

```sh
cargo test --locked -p coven-workspace --all-features
cargo test --locked -p coven-workspace live_read_only -- --ignored
```

Build the CLI with `cargo build --locked -p coven-cli --features local-layout` for `/ai`. Set `COVEN_WORKSPACE_OLLAMA_PORT` only for a trusted private Ollama service on 127.0.0.1 with cloud disabled and a locally installed `gpt-oss:20b`. There is no model download or fallback. Review the instruction before submitting. Only the typed instruction, layout vocabulary and temporary record IDs go to that service. Try `/ai Show signals followed by change with compact density`. Esc discards the proposal. The request is bounded to 90 seconds, with a 512-byte proposal limit. The same revision and a refreshed authorized view are required before applying a layout. Use `cargo test --locked -p coven-workspace --features local-layout local_model -- --ignored` to exercise that explicit service.

Home adapts the supplied Rust reference and bundles its portrait PNGs, icons and crown dot data. The HTML reference and its runtime are not required. The opt-in workspace does not migrate Chat or Cave or change their runtime defaults. For rollback, leave the native route. The additive receipt capability is safe to omit.

## Native Home qualification

Build the CLI and run the Unix PTY checks with Python 3.11 or newer and `pyte==0.8.2` in a disposable environment. Each check creates a private home and project. The first two runs exercise text and emulated graphics. The final two runs start a real local daemon with a deterministic offline Codex fixture. These tests do not establish live provider availability.

```sh
cargo build --locked -p coven-cli --bin coven
python3 scripts/native-home/home_smoke.py target/debug/coven --voice --harnesses
python3 scripts/native-home/home_smoke.py target/debug/coven --voice --harnesses --kitty
python3 scripts/native-home/home_daemon_smoke.py target/debug/coven
python3 scripts/native-home/home_daemon_smoke.py target/debug/coven --kitty
cargo test --locked -p coven-cli --bin coven measure_native_conversation_frames -- --ignored --nocapture
```

An optional `--screenshots DIRECTORY` on the PTY commands saves locally rendered HTML and plain text frames for comparison. A real graphics terminal is still needed to judge font metrics and protocol support. Compare the same toolchain, build profile and terminal dimensions when measuring frame times.
