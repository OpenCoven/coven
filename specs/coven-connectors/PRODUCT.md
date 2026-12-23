# Coven Connectors v1: Gmail

**Status:** Draft v1 · 2026-12-23
**Owner:** Coven runtime
**Issue:** [#2314](https://github.com/OpenCoven/coven/issues/2314)
**Scope:** specification only. Nothing here is implemented yet. Code claims were read at `fc3a50c3`.

## Summary

A Coven Connector links a user's account once, on their own machine. The daemon keeps the credential and calls the service, and the harness gets narrow tools instead of a token. The same connector can then serve any harness that has been proven to run in its restricted session profile.

Gmail is the first connector. Version 1 is read-only.

## 1. Connector contract

A connector is a compiled-in daemon descriptor, not a plugin. It declares:

- `id`, `display_name`, `auth` (`oauth-pkce`, `pat`, `none`) and exact `scopes`
- `tools[]`: name, input schema, `read` or `write` class, result limits
- `session_profile`: the only profile it may attach to
- `content_trust`: `untrusted` for Gmail
- `setup_hint` and `revoke` behavior

Write tools are off by default and need human approval per call. Gmail v1 has none.

| Gmail tool | Returns |
|---|---|
| `search(query, max_results ≤ 25)` | id, From, Subject, Date |
| `get_message(id, summary\|full)` | headers; body only if enabled for this session |
| `list_labels()` | label names |

Snippets are omitted while bodies are off. No attachments. Results are marked as untrusted data, which is a hint to the model, not a control.

**Sender allowlist:** required and non-empty. The daemon checks every returned message, including direct ID lookups:

- The From domain is an exact match or true subdomain.
- Google's own topmost `Authentication-Results` header records a DMARC pass for that domain. Missing or ambiguous results are refused.

## 2. Broker and session binding

New module: `crates/coven-cli/src/connectors/`. The daemon alone holds credentials and calls Google.

Extract the channel from `crates/coven-cli/src/automations/scoped_read/channel.rs`. It already provides a private directory, a random token kept out of argv, one accepted connection, and refusal after close. Generalize its hardcoded server name, relay arguments and environment names.

Each grant binds connector, account, session, familiar, profile digest, body setting and expiry (proposed: 30 minutes). Grants live in daemon memory, so a restart revokes them. Every call rechecks the grant before contacting Google and again before releasing a result.

Enabling requires confirmation outside the harness: a terminal prompt first, a Cave dialog later. A hostile same-user process could imitate this, so it is a disclosed risk, not a boundary.

## 3. Credential storage

The refresh token and client secret go only in the OS store. Access tokens stay in daemon memory. A locked or missing store means "unavailable", with no file fallback.

| OS | Store | v1 status |
|---|---|---|
| macOS | Keychain via native API, this-device-only, no iCloud sync, restricted to the signed daemon | First. Requires a signed `coven` binary: the repository has no macOS signing today, and without it the restriction is weak. Signing lands before any real credential is stored |
| Linux | Secret Service, not the kernel keyring | Later. Headless is unavailable |
| Windows | Credential Manager, local persistence | Later. The channel is Unix-only and needs an owner-only named pipe |

## 4. Mail session profile: `mail-read.1`

Modeled on `r0-read.2` in `runtime_envelope.rs`: no native tools, one MCP server, no setting sources, no slash commands, no harness session persistence. This excludes shell, web, file writes, other MCP servers and familiar calls.

The daemon enforces it:

1. **Before launch:** check the harness version and binary hash, refuse if machine policy exists, clear the environment, and use an empty working folder and temporary home.
2. **At launch:** the daemon builds all arguments. Callers cannot add any. `coven run` and direct Cave launches cannot attach Gmail.
3. **At init:** the broker serves no call until the init event shows exactly the expected version, tools, server and permission mode. A mismatch kills the session.
4. **At exit, expiry or disconnect:** close the channel.

Inherited constraints:

- `r0-read.2` admits only Claude Code 2.1.305, with one darwin-arm64 binary hash. Updates need new proof.
- `--bare` uses an Anthropic API key, not a Claude subscription login.
- It is one-shot. Follow-up questions start a new session.
- A familiar's identity preamble can be passed in. Its files, memory and other chats are not available.

## 5. Harness matrix

| Harness | v1 |
|---|---|
| Claude Code | First, pinned version, after `mail-read.1` proof |
| Codex | Next, straight after the first slice. Refused until it passes the same escape tests. Coven's "full" maps to `danger-full-access` |
| All others | Refused |

Working across providers is the purpose of connectors, so the Codex proof comes before Linux, Windows and further connectors. If it cannot be proven, ship Claude Code only and record why. Never weaken the profile to add a harness.

## 6. Keeping results out of `events.payload_json`

Today `output_observer_with_cleanup` in `daemon/runtime.rs` passes raw output chunks to `EventWriter::record_output`. Claude's stream includes tool results, so mail would be stored. Redaction would not catch it.

Mail sessions use a separate observer that filters **before** `record_output`:

- Buffer to complete JSON lines, with a size cap.
- Keep only assistant text, final result text, and minimal init and status fields.
- Replace tool calls with tool name and audit ID, dropping arguments. Drop tool results and thinking.
- Drop unknown frames, malformed lines, stderr and partial trailing lines, recording only a count.
- Never write raw artifacts, even if `persist_raw_artifacts` is on.

Assistant replies that quote mail are still stored.

## 7. Audit schema

New SQLite table `connector_calls`:

`id, created_at, connector_id, connection_id, session_id, familiar_id, tool, profile_digest, bodies_enabled, outcome, refusal_code, result_count, withheld_count, bytes_returned, duration_ms`

Queries, message IDs, senders, subjects and bodies are omitted. The row commits before the result is released; if it fails, the result is withheld. Retention follows `log_retention_days`.

A second table, `connector_connections`, holds non-secret state: account, scopes, allowlist, status.

## 8. OAuth and disconnect

- User-supplied Desktop client, system browser, S256 PKCE, single-use `state`, and a short-lived listener on `127.0.0.1` with a random port.
- Request only `gmail.readonly`. Reject missing or extra scopes.
- Read the account address from Gmail's profile endpoint and have the user confirm it before saving.
- The client secret is entered through a hidden prompt, never argv.
- **Disconnect:** close channels, drop access tokens, attempt Google revocation, then delete locally whatever Google answers. Report a revocation failure with manual removal steps.

## 9. Trust-layer wording

The [trust layer contract](../coven-trust-layer/PRODUCT.md) is amended in the same change as this spec. It separates secrets found in session content, which are never stored, from credentials a user chose to connect, which live only in the OS credential store. It also records the existing Anthropic key file at `COVEN_HOME/credentials/anthropic-api-key`.

**Users are told:**

- The credential is "not passed to the harness", never "unreachable".
- The model provider receives mail the agent reads.
- Injected mail can distort answers or plant links. Pasting output into a full-access session reopens the exfiltration path.
- Google's scope covers the whole mailbox, including password resets and login codes. The allowlist is Coven's filter, not Google's, so a stolen token bypasses it.
- Replies quoting mail stay unencrypted in SQLite for 30 days by default, visible over `/v1`.

## 10. Tests

All use a scratch `COVEN_HOME` and a fake Google server.

- **Secrets:** canaries absent from harness env, argv, MCP config, events, logs, errors, crash output and transcripts. Redact `ya29.`, `1//` and `GOCSPX-`.
- **Persistence:** canary mail absent from tool events and audit, including split chunks, malformed frames and stderr.
- **Isolation:** injected requests for shell, web, file, MCP and familiar calls fail in each enabled harness.
- **Allowlist:** `OR` queries, direct IDs, lookalike domains, display names, forged From and forged authentication headers fail.
- **Channel:** replay, second connection, expiry, wrong session, restart and post-disconnect calls refused.
- **OAuth:** PKCE, `state`, loopback and scope checks.
- **Failure:** locked store, failed audit write and failed revocation behave as specified. Rate and result limits hold.
- **Cave:** no automatic loading of remote images or links in mail replies.

## 11. PR breakdown

| PR | Contents |
|---|---|
| 1 | This spec and the trust-layer amendment |
| 2 | Contract, shared channel, grants, audit, output filter, fake connector |
| 3 | `mail-read.1` on Claude Code, with escape tests |
| 4 | macOS Keychain, OAuth, disconnect |
| 5 | Gmail search, allowlist, CLI |
| 6 | Codex proof |
| 7 | Message reads, bodies, labels, Cave UI |
| 8 | Linux and Windows |

macOS signing is separate work that must land before a real credential is stored.

## 12. Smallest first slice

PRs 1-5: Apple Silicon Mac, Claude Code, terminal only, one connected account, `search` only, headers only.

`coven connectors ask gmail --familiar <id> "Which recruiters wrote this week?"` (proposed command)

The user confirms, the daemon starts a one-shot mail session, and the familiar answers from sender, subject and date.

Before a real account is connected: isolation passes in each enabled harness, signing is settled, section 10 passes for the shipped scope, and Salem has reviewed the code.

## 13. Decisions and open questions

Decided by the maintainer on 2026-12-23:

- Connector credentials may be stored in the OS credential store, as section 9 describes.
- Mail is read only in a dedicated session with no other tools, files or chats.
- The first slice may require an Anthropic API key, billed separately from a Claude subscription.
- The macOS binary will be signed with the maintainers' Apple Developer identity.

Open:

- Whether mail sessions need shorter retention than `log_retention_days`.
- Which sender domains, if any, setup should suggest. The allowlist always starts empty.
- How a subscription login could meet the same isolation proof.
