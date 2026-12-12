<p align="center">
  <img src="assets/opencoven.svg" alt="OpenCoven logo" width="96" height="96">
</p>

# @opencoven/coven

OpenClaw ACP runtime bridge for local Coven daemon sessions.

This package installs an **opt-in** OpenClaw plugin with plugin id `opencoven-coven` and ACP backend id `coven`. It lets OpenClaw route ACP coding sessions through a local Coven daemon while keeping OpenClaw's direct ACPX backend as a separately configurable fallback.

OpenClaw core does not include OpenCoven or Coven. This package is the integration boundary: OpenClaw ACP runtime calls enter the plugin, and the plugin talks to the local Coven daemon over the configured Unix socket.

## Requirements

- OpenClaw `>=2026.4.26`
- A local Coven daemon with its Unix socket at `~/.coven/coven.sock` by default
- Harness auth/config handled by the harness itself, for example Codex or Claude Code

See [`../../docs/AUTH.md`](../../docs/AUTH.md) for Coven's auth and local-access model. This plugin does not receive provider credentials and does not authenticate to Coven with OAuth, JWTs, bearer tokens, API keys, or cookies. It validates the configured local socket trust anchor and then relies on the Rust daemon to enforce launch, path, harness, session, input, and kill policy.

## Install

Install the external plugin from ClawHub:

```bash
openclaw plugins install clawhub:@opencoven/coven
```

During development, install from a local checkout:

```bash
openclaw plugins install ./packages/openclaw-coven --force
```

## Configure

Minimal opt-in config:

```json5
{
  acp: {
    enabled: true,
    backend: "coven",
    defaultAgent: "codex",
  },
  plugins: {
    entries: {
      "opencoven-coven": {
        enabled: true,
        config: {
          covenHome: "~/.coven",
        },
      },
    },
  },
}
```

`allowFallback` defaults to `false`. Enable it only when you intentionally want failed/unavailable Coven launches to fall back to another ACP backend such as `acpx`.

By default, the plugin only maps OpenClaw ACP agent ids for the current Coven v0 scope: Codex and Claude Code. Future harness ids, such as Hermes, must be explicitly configured in `harnesses` after the Rust daemon supports and validates them through the generic adapter contract. Do not add special-case OpenClaw or Hermes logic to the daemon.

## Architecture

The plugin:

1. Registers an ACP runtime backend named `coven`.
2. Checks Coven daemon health through the configured Unix socket.
3. Launches sessions with `POST /api/v1/sessions`.
4. Polls `/api/v1/events?sessionId=...` for output and exit events.
5. Maps Coven events into OpenClaw ACP runtime events.
6. Records the Coven session id on the ACP runtime handle.

OpenClaw remains responsible for chat/session routing, ACP bindings, task state, and user-facing delivery. Coven owns project-scoped harness supervision, session metadata, attachability, and event history.

The plugin is a client, not a trust root. The Rust daemon must still validate project roots, cwd, harness ids, session ids, input, and kill requests before acting.

## Safety boundaries

- Disabled by default.
- Requires explicit `plugins.entries["opencoven-coven"].enabled = true` and `acp.backend = "coven"` selection.
- Does not auto-start Coven.
- Does not expose OpenClaw tools to Coven-managed harnesses.
- Restricts socket configuration to `<covenHome>/coven.sock`.
- Rejects unknown ACP agent ids unless explicitly mapped in plugin config.
- Must not be treated as permission to expose the Coven daemon socket through TCP, browser, mobile, or remote transports.

## Version compatibility

| Plugin version | Coven daemon | Notes |
|---|---|---|
| `@opencoven/coven@2026.4.28` | Coven 2026.4.x | Initial tested version pair. Fixture responses live in `src/fixtures/v2026.4/`. |

The compatibility tests in `src/compat.test.ts` verify the plugin against
minimal fixtures for the bridge-required field subset. They are not exhaustive
copies of each current Rust response. When the daemon changes a bridge-consumed
field from `/api/v1/health`, `/api/v1/sessions`, or `/api/v1/events`, update the
matching fixture and re-run the tests.

The minimal fixture field names follow the Rust daemon's serialization rules:
- `GET /api/v1/health` — camelCase `ok`, named contract
  `apiVersion: "coven.daemon.v1"`, `covenVersion`, and the bridge-required
  capability subset `sessions`, `events`, `eventCursor`, `structuredErrors`,
  `executionBindingContracts`, and `requestAdoptionContracts`. `daemon` is
  nullable; when present, its non-null fields are `pid`, `startedAt`, and
  `socket`.
- `GET /api/v1/sessions`, `POST /api/v1/sessions`, `GET /api/v1/sessions/:id` — snake_case (`project_root`, `exit_code`, `created_at`, `updated_at`)
- `GET /api/v1/events` — snake_case (`session_id`, `payload_json`, `created_at`)

The complete current Rust health-capability DTO has 20 common fields and an optional Windows-only 21st field, `lifecycleShutdown: "observed-workers-v1"`, and is maintained in the canonical [API contract](../../docs/API-CONTRACT.md#get-apiv1health) rather than duplicated here. It includes `projectsV1` for owner-local Project reads, `hostSync` for owner-local folder sync, `requestAdoptionContracts`, which the adopted methods require, and `sessionPolicyContracts`, which advertises the refusal-only restricted-session boundary; the six-field fixture subset above is not exhaustive.
A store-backed response may also include the optional top-level `hub` summary.

Separately, `GET /api/v1/api-version` is a legacy route-family diagnostic with
literal `apiVersion: "v1"` and `supportedApiVersions: ["v1"]`; this is not
proof of named-contract support.

Clients negotiate compatibility with `GET /api/v1/health`, verify its named
`apiVersion`, and check every capability required by an operation before
sending a dependent request. Capabilities advertise availability and never grant permission.

### Adopted client methods

| Method | Dedicated route | First adoption | Exact replay |
|---|---|---|---|
| `launchAdoptedSession` | `POST /api/v1/adopted-sessions` | `201 SessionRecord` | `200 SessionRecord` |
| `sendAdoptedInput` | `POST /api/v1/sessions/:id/adopted-input` | `202 {"adopted":true,"replayed":false,"delivery":"not_asserted"}` | `200 {"adopted":true,"replayed":true,"delivery":"not_asserted"}` |

Before either mutation, the client calls `GET /api/v1/health` and negotiates
in a fixed, three-step order. First it requires `health.apiVersion`
to be the exact string `coven.daemon.v1`.
Second it requires `health.ok === true`.
Only after both checks pass does it require
`health.capabilities.requestAdoptionContracts` to be an array containing the
exact `psyche.request_adoption.v1` string.
A missing, null, non-string, wrong-case, near-match, or otherwise unsupported
`health.apiVersion` fails closed on its own, before `health.ok` or the capability
is inspected. A valid `health.apiVersion` with missing, null, false, or
non-boolean `health.ok` fails on the health check before capability inspection;
a valid `health.apiVersion` and exact `health.ok === true` with a missing,
malformed, or unsupported capability advertisement fails on the capability
check instead.
Any health transport, API-version, health-ok, or capability failure sends zero
POST requests and never falls back to a legacy mutation. That O3 capability
advertises the composite adopted-route contract; the client does not independently gate
these adopted methods on `executionBindingContracts`. It
does not replace proof: every adopted request must still carry a complete,
exact O2 `executionBinding` proof. Non-2xx daemon responses surface as
`CovenApiError` with their HTTP status and response body. Adoption asserts
durable responsibility, not delivery or completion; the normative shape,
errors, ordering, and retention rules live only in the canonical
[request-adoption contract](../../docs/API-CONTRACT.md#psyche-request-adoption-contract-v1).

### Reply attribution rendering

`createReplyAttributionClient(socketPath).resolve({ reference })` asks the
daemon to resolve a familiar reply reference under contract
`coven.reply_attribution.v1` and returns a `ReplyPresentation`: whether the
daemon verified the statement, the label to present it with, the speaker the
daemon recorded, and whether the exchange can be continued. `presentReply`
applies the same rules to an answer obtained another way.

The client only renders. It calls the route only when
`health.capabilities.replyAttributionContracts` contains the exact contract
string. An older daemon is never asked, and an unknown answer, an
`attribution_not_found` refusal and an older daemon are all presented as
unverified. Any other failure surfaces as `CovenApiError`. The normative shape
lives in the canonical
[reply attribution profile](../../docs/API-CONTRACT.md#reply-attribution-profile-covenreply_attributionv1).

## Development notes

The source lives in the Coven repo so the bridge can mature with the Coven daemon/API. Do not add Coven or OpenCoven code back into OpenClaw core as part of normal plugin work.

Because the plugin is externalized, the Coven socket API is a compatibility contract. The plugin uses the named `coven.daemon.v1` contract served under `/api/v1` and verifies `GET /api/v1/health` before launching sessions. Plugin changes should be tested against representative daemon responses, and daemon changes that affect `/api/v1/health`, `/api/v1/sessions`, `/api/v1/events`, input, or kill behavior should update this package in the same repo.
