---
source_adjacent_reason: "Defines capability negotiation for the daemon contracts implemented in this repository."
summary: "Use GET /api/v1/health to negotiate apiVersion and capabilities before depending on response shapes."
read_when:
  - Writing a client handshake
title: "Capabilities handshake"
description: "How clients handshake with the Coven daemon by negotiating apiVersion coven.daemon.v1 and the capabilities object before calling sessions or events."
---

Start compatibility negotiation with `GET /api/v1/health`. Its `apiVersion`
must name the expected contract, currently `coven.daemon.v1`. Then check every
capability required by the operation before sending a dependent request.
Capabilities advertise availability and never grant permission.

Treat a missing, false, or malformed required capability as unsupported and
fail before sending the dependent request. Clients should ignore unknown
additive capabilities.

Cache negotiation only while it remains bound to the same daemon instance.
Local clients should fingerprint the connected Unix peer and socket identity,
or the Windows named-pipe server process and creation identity, during health.
Before sending any dependent request, verify the new connection has the same
fingerprint. If the endpoint was replaced, send no dependent bytes, discard
the cache, and negotiate again. Never automatically replay a mutation; a read
retry, if offered, must be explicit and bounded.

For example, a client must require `capabilities.sessionLaunchPolicy === true`
before adding `launchPolicy` to `POST /api/v1/sessions`. The capability says
the daemon understands that request shape; it does not grant filesystem
authority. The daemon still validates the exact policy and accepts only
absolute, existing, canonical additional directories in the explicit write
set, including an explicitly named external mission workspace when needed.
This capability is `true` only on the owner-gated local IPC transport. TCP
health reports it as `false`, and TCP rejects the field even when Host and
Origin pass their separate loopback/allowlist checks.

`GET /api/v1/api-version` is a legacy route-family diagnostic. Its literal
`apiVersion: "v1"` and `supportedApiVersions: ["v1"]` values describe the
`/api/v1/*` namespace. New clients must not use it as proof of
`coven.daemon.v1` support.

See [Daemon overview](/daemon/index) and [API contract](/reference/api-contract).

Claude scoped-write clients independently require `capabilities.sessionClaudeWriteScope === true` before sending `writeScope`; absence is unsupported. This owner-local parsing capability does not establish a qualified platform/executable or grant authority. The separate [scoped-write contract](../API-CONTRACT.md#claude-scoped-writes-v1) preserves Full and Codex `launchPolicy` semantics.

Clients that need a read-only main session independently require `capabilities.mainSessionReadOnly === true` before sending `permission` to `POST /api/v1/main-session/turn`. An older daemon ignores the field and launches without it, so absence means the client must not ask. See [Read-only scopes](../API-CONTRACT.md#read-only-scopes).
