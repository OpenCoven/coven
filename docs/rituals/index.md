---
summary: "Archive, summon, sacrifice — Coven's explicit verbs around destructive session operations."
read_when:
  - Cleaning up the active session list
  - Explaining destructive operations to a new user
title: "Rituals"
description: "Rituals are Coven's human-friendly session-management verbs: summon, attach, archive, sacrifice. Product language with precise, conservative safety behavior."
---

Rituals are Coven's human-friendly session-management verbs. Ritual names are product language. The safety behavior underneath them stays precise and conservative.

<Columns>
  <Card title="Archive" href="/rituals/archive" icon="archive">
    Hide a non-running session. Reversible. Events preserved.
  </Card>
  <Card title="Summon" href="/rituals/summon" icon="moon-star">
    Restore an archived session, then replay/follow it.
  </Card>
  <Card title="Sacrifice" href="/rituals/sacrifice" icon="flame">
    Permanently delete an eligible non-running, unadopted session and its events. Adopted/reserved sessions are retained.
  </Card>
  <Card title="Kill" href="/reference/cli-kill" icon="octagon-x">
    Stop a running session's process. Events preserved.
  </Card>
</Columns>

## Why ritual names?

The three operations on finished sessions have very different consequences:

- **Archive** is reversible and keeps the ledger.
- **Summon** brings an archived session back into the active list.
- **Sacrifice** is destructive, refuses live and adopted/reserved sessions, and requires `--yes` so beginners do not delete eligible work by accident.

Plain `delete` would invite muscle-memory mistakes. Plain `hide` would lose the symmetry with **summon**. Ritual names make the intent visible.

## Safety rules

| Ritual | Refuses live? | Reversible? | Confirmation? |
|---|---|---|---|
| Archive | yes, refuses live | yes, via summon | no |
| Summon | n/a | n/a | no |
| Sacrifice | yes; also refuses adopted/reserved | **no** | requires `--yes` |
| Kill | only acts on live | events preserved | no (Unix-like CLI only) |

For retained adoption evidence, sacrifice reports: `session adoption evidence
is retained; sacrifice is unavailable until an approved retention/fence
contract resolves it`. O3 defines no retention expiry or release.

The session browser surfaces every ritual as a labeled action. On Unix-like
hosts, the CLI exposes them as explicit verbs (`coven archive <id>`, `coven
summon <id>`, `coven sacrifice <id> --yes`, `coven kill <id>`). On Windows, a
named-pipe-capable local integration requests
`POST /api/v1/sessions/:id/kill` from the daemon that owns a live session.

## Related

- [Session lifecycle](../sessions/lifecycle.md)
- [CLI: coven kill](../reference/cli-kill.md)
- [CLI: coven archive](../reference/cli-archive.md)
- [CLI: coven summon](../reference/cli-summon.md)
- [CLI: coven sacrifice](../reference/cli-sacrifice.md)
