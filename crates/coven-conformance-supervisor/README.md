# `coven-conformance-supervisor`

Independent Windows Job Object audit process supervisor
(`coven.automations.windows-job-supervisor.v1`) for Automations conformance
runner isolation.

> This crate provides independent audit process mechanics for conformance runs;
> it is not Runtime Authority or a general-purpose session sandbox.

## What lives here

- `src/lib.rs`, `src/protocol.rs`, `src/command.rs`, `src/control.rs` —
  supervisor ABI, request/response protocol, and control messages.
- `src/job.rs`, `src/worker.rs`, `src/coordinator.rs`, `src/pipe.rs` —
  Windows Job Object supervision, worker lifecycle, and named-pipe transport.
- `src/image.rs`, `src/lease.rs`, `src/transfer.rs`, `src/panic_site.rs` —
  verified image checks, leases, artifact transfer, and diagnostic panic sites.
- `src/bin/` — supervisor binary entrypoint.

## References

- Automations readiness: [docs/roadmaps/coven-automations-readiness.md](../../docs/roadmaps/coven-automations-readiness.md)
- Codebase map: [docs/architecture/codebase-map.md](../../docs/architecture/codebase-map.md)
