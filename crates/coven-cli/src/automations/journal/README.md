# Approving a Cave journal command

The owner-local control action `coven.automations.journal.v1` supports the daily reflection in OpenCoven/coven-cave#6579. Unix is the only supported execution platform. Require the dedicated `coven.automations.journal` capability with status `available`, policy `requiresApproval` and the exact versioned action before offering approval. If the action is absent, the version is unknown or the request fails, keep the routine paused and explain that the installed daemon cannot perform this approval. Never substitute a shell allow rule.

## Owner flow

1. Save the routine and inspect its current revision over owner-local IPC. Send the following payload through the control action endpoint.

```json
{
  "action": "coven.automations.journal.v1",
  "id": "journal-reflection-nova",
  "operation": { "kind": "inspect" }
}
```

2. Read the saved definition at the returned revision. Show the owner the familiar, routine, exact installed script, SHA-256, ordered arguments, and data it will read. Explain that it reads journal entries, filters local session metadata for this familiar, and optionally reads board cards and lists changed workspace files. The session tool queries the local ledger before filtering. Treat its output as private. A save, activation or run request never grants permission.
3. Only after explicit approval, submit the reviewed revision, definition digest and current generation. The example uses placeholder paths and digest. Replace these with the actual canonical paths and digest. Use the literal `-` for each omitted optional input.

```json
{
  "action": "coven.automations.journal.v1",
  "id": "journal-reflection-nova",
  "operation": {
    "kind": "approve",
    "generation": 0,
    "revision": 1,
    "digest": "<inspected definition digest>",
    "invocation": {
      "script": "/absolute/Cave/routine-scripts/journal-context.sh",
      "sha256": "ba908f2e67508732a8de15768a38158902869192e1c3205d2e66e39ac8970d8b",
      "args": ["nova", "/absolute/Nova journal", "-", "/absolute/Cave/board.json"]
    }
  }
}
```

4. Require an accepted response and the new generation. A stale request needs fresh inspection and an owner decision. A recorded grant may be stale. Compare the inspected grant revision to the current revision. Any new revision, including activation that changes the revision, needs new approval before dispatch.
5. Revoke with the current generation. Revocation survives daemon restart and prevents reuse of earlier approvals. It cannot retract data already delivered to a running session.

```json
{
  "action": "coven.automations.journal.v1",
  "id": "journal-reflection-nova",
  "operation": { "kind": "revoke", "generation": 1 }
}
```

## Execution and qualification

Coven verifies the saved command and runs the reviewed bytes in a contained child before launching the harness. Step 1 receives the resulting facts as data. Existing write permissions remain in force. A changed digest requires review of the new Cave source in Coven as well as fresh owner approval. The fixture in this directory comes from Cave revision `b0fa4d07` in `src/lib/server/routine-scripts.ts` under the adjacent MIT license.

The process uses system utilities and requires `jq`. Directory checks reject redirected inputs at admission and before handing off the result. They assume trusted owner-controlled storage throughout the run, as a process with the owner's filesystem privileges could replace data during a read.

For release acceptance, record client and daemon versions, approve an active saved routine and observe one unattended execution. Verify the expected new dated file independently and preserve existing human entries. Change the script at the same path, verify refusal and check that no new entry appeared. A successful process exit alone cannot establish delivery.
