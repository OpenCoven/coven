# Contributing to OpenCoven / Coven

> **Contribution Status — Updated July 2026**
>
> External Pull Requests are open. Please start from an issue for larger changes
> and include the readiness packet requested by the PR template.

Coven is built as a small, boring Rust authority layer with TypeScript integration packages around it. The development loop should keep that boundary clear.

OpenCoven is MIT licensed and community-driven. We want contributing to be easy, open, and safe for everyone.

## How to Contribute

1. Fork the repository (or branch directly if you have push access).
2. Create one branch per change, named for the concern it addresses in the same
   conventional-commit style used for subjects (`feat:`, `fix:`, `docs:`,
   `chore:`, `refactor:`) — for example `fix/448-cli-help-text`.
3. Make your changes with signed-off commits: `git commit -s`. Sign-off is
   required for every commit — see
   [OpenCoven DCO and Patent Terms](#opencoven-dco-and-patent-terms) below.
4. Open a pull request with a clear description and fill in the PR template.

For larger changes, start from an issue first and include the readiness packet
requested by the PR template. AI agents should also read [AGENTS.md](AGENTS.md)
for the claim registry and worktree workflow layered on top of this guide.

## Prerequisites

- Rust through `rustup`: `rust-toolchain.toml` pins the exact version CI and
  releases build with, and rustup installs it on first use. A `cargo` that
  does not come from rustup (Homebrew's, for example) ignores the pin, so put
  `~/.cargo/bin` ahead of it on `PATH`.
- Git
- For package/plugin work: the exact Node.js version in `.node-version`, which
  CI, releases and the verifier all use. `packages/channels` uses `npm`.
  `packages/openclaw-coven` uses the exact `pnpm` version in its
  `packageManager` field; CI activates it with
  `corepack prepare pnpm@<version> --activate`. There is no root npm package,
  so package commands run inside the package directory.
- A supported harness CLI for manual smoke tests, usually Codex or Claude Code

## Contributor First 10 Minutes

Use this path for a fresh source checkout before opening a docs or code PR:

```bash
git clone https://github.com/OpenCoven/coven.git
cd coven
cargo build --workspace
cargo run -p coven-cli -- doctor
cargo test -p coven-cli --test smoke -- --nocapture
```

A healthy first pass means the workspace builds, `doctor` prints the local store/project/harness status, and the smoke test passes. It is okay if `doctor` reports Codex or Claude Code as missing as long as it gives install/setup guidance; install and authenticate a real harness only before running manual `coven run ...` sessions.

The smoke test is safe for first-time contributors because it uses an isolated temporary `COVEN_HOME` and injects a fake `codex` executable into `PATH`. It does not require private Codex or Claude credentials.

After this first pass, use the fuller local loop below. For product context,
start with the [README](README.md) and the canonical
[Getting started](https://docs.opencoven.ai/docs/guide/getting-started) guide.

## Local Development

Use `bash scripts/dev-verify.sh --quick` for the fast verification loop,
`--pr` for local PR preparation, or `--full` for additional native feature
checks. Add `--plan` to inspect the commands without executing them. The
[verification contract](docs/development/dev-verification.md) defines every
tier, prerequisite, failure status, and check that remains CI-only. Local
success does not replace the protected-main CI gate. The canonical commands
below remain usable individually.

1. Build the workspace:

```bash
cargo build --workspace
```

2. Run the Rust checks:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

3. Check local harness availability:

```bash
cargo run -p coven-cli -- doctor
```

4. Run the contributor-safe smoke loop when changing daemon, session, attach, or session ritual behavior:

```bash
cargo test -p coven-cli --test smoke -- --nocapture
```

The smoke test uses an isolated temporary `COVEN_HOME` and injects a fake `codex` executable into `PATH`, so it does not require private Codex or Claude credentials.

For Automations changes, run the source-bound native audit from a clean,
committed checkout with Node.js 24 and a credential-free GitHub `origin`
(fork origins are preserved):

```bash
node conformance/automations/runner/audit.mjs --output /tmp/coven-automations-audit
```

Use a new output directory outside the checkout. This builds the native target
with locked dependencies and retains the protocol bundle, job, and audit result.
The source check includes ignored files: use a clean task worktree and keep
`CARGO_TARGET_DIR` outside it when reusing a build cache. The audit itself
defaults to temporary external build storage. It requires no provider
credentials. The host compiler, flags, wrappers and Cargo configuration remain
caller-trusted: this is not a hermetic or reproducible-build attestation, and
configured origin is not proof of remote commit membership.
Passing the enumerated audit suites is
not production certification; see the
[native readiness gates](docs/roadmaps/coven-automations-readiness.md).

5. Exercise the CLI manually from a disposable project when changing runtime behavior:

```bash
cargo run -p coven-cli -- daemon start
cargo run -p coven-cli -- run codex "say hello from coven"
cargo run -p coven-cli -- sessions
cargo run -p coven-cli -- daemon stop
```

Use a throwaway repository for smoke runs. Do not run untrusted prompts or harnesses in sensitive projects.

## Recommended Daily Workflow

Before allocating a task checkout, fetch current main, inspect `coven claim status` and open PRs, then use `python3 scripts/task-worktree.py create --issue <N> --branch <branch> --path <path>`. After the required checks, publish with `python3 scripts/task-worktree.py publish --issue <N> --expected-head <verified-sha> --expected-branch <verified-branch>`. These commands share a lock and enforce task worktree/local branch allocation and live remote publication budgets. Follow the [worktree lifecycle and pruning procedure](docs/development/worktree-lifecycle.md) when a budget is exceeded and after delivery.

1. Keep one clean checkout for running tests and release checks.
2. Use one feature branch/worktree per change.
3. Keep Rust runtime changes separate from package/plugin documentation where possible.
4. Re-run `cargo fmt`, `cargo clippy`, and `cargo test` before opening a PR.
5. If you touch `packages/channels` or `packages/openclaw-coven`, `bash scripts/dev-verify.sh --pr` selects that package from your changed paths and runs its install, build and tests; add `--plan` to see the commands first. The [verification contract](docs/development/dev-verification.md) is the source of those commands. To run them by hand, work inside the package directory: `npm ci`, `npm run build` and `npm test` in `packages/channels`; `pnpm install --frozen-lockfile --ignore-scripts`, `pnpm run build` and `pnpm test` in `packages/openclaw-coven`.

## Architecture Rules

- Rust owns process launch, cwd/project-root validation, PTY lifecycle, session persistence, and socket request enforcement.
- Socket clients are not trusted, including comux and the OpenClaw plugin.
- TypeScript clients may improve UX, but must not become the authority boundary.
- Keep harness support focused on Codex, Claude Code, and GitHub Copilot CLI until policy and adapter contracts are stable.
- Do not place Coven code in OpenClaw core. The integration belongs in `packages/openclaw-coven` and publishes as `@opencoven/coven`.

## Documentation Rules

OpenCoven docs should be public, direct, and concrete:

- Say **OpenCoven** for the ecosystem/org and **Coven** for the CLI/daemon product.
- Keep the terminal command as `coven`; do not tell users to run `opencoven` or `@opencoven` as a command.
- Use the canonical community references: `discord.gg/opencoven` and `@OpenCvn`.
- Be precise about package status: npm packages are published for early adopters, but Coven remains an early local-first MVP.
- Keep VMUX/comux comparisons high-level: Coven is the runtime substrate, comux is the cockpit, VMUX is not required to understand Coven.

## Pull Request Workflow

1. For larger changes, start from an issue and include the readiness packet
   requested by the PR template.
2. Keep changes scoped and reviewable.
3. Sign off every commit (`git commit -s`); see
   [OpenCoven DCO and Patent Terms](#opencoven-dco-and-patent-terms).
4. Run the relevant checks:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
python scripts/check-secrets.py
python3 scripts/check-coven-privacy.py --staged
```

If your change only touches one routed CI surface (for example docs, npm, or a
single Rust crate), say that clearly in the PR and explain which local checks
cover it. Reviewers and CI may then rely on the matching routed jobs instead of
expecting every matrix leg; broad or cross-surface changes should still be
validated with the full local check set above.

5. Include smoke-test notes for runtime or API changes.
6. Update docs when command behavior, API behavior, or trust boundaries change.

## OpenCoven DCO and Patent Terms

### Developer Certificate of Origin (DCO)

OpenCoven uses the **Developer Certificate of Origin (DCO) v1.1** for all contributions. This is a lightweight mechanism — not a CLA — that asks you to certify that you have the right to submit what you're submitting.

By making a contribution to this project, you certify that:

> (a) The contribution was created in whole or in part by you and you have the right to submit it under the open source license indicated in the file; or
>
> (b) The contribution is based upon previous work that, to the best of your knowledge, is covered under an appropriate open source license and you have the right under that license to submit that work with modifications, whether created in whole or in part by you, under the same open source license (unless you are permitted to submit under a different license), as indicated in the file; or
>
> (c) The contribution was provided directly to you by some other person who certified (a), (b) or (c) and you have not modified it.
>
> (d) You understand and agree that this project and the contribution are public and that a record of the contribution (including all personal information you submit with it, including your sign-off) is maintained indefinitely and may be redistributed consistent with this project or the open source license(s) involved.

### How to Sign Off

Add a `Signed-off-by` line to your commit message:

```
git commit -s -m "Your commit message"
```

This produces:

```
Your commit message

Signed-off-by: Your Name <your.email@example.com>
```

### Patent Non-Assertion

By contributing, you additionally agree not to assert any patent claims — now held or later acquired — against this project or its users that arise from your contribution. See [PATENTS](./PATENTS) for the full non-assertion pledge.

## What We're Looking For

- Bug fixes and reliability improvements
- Documentation and example improvements
- New skills, tools, and integrations
- Performance improvements
- Community-requested features

## What We're Not

OpenCoven is not a contribution vehicle for proprietary forks. If you are building a closed-source derivative of OpenCoven's architecture, please do not use contribution as a means to learn implementation details that are not yet public. We welcome genuine collaborators.

## Maintainer Checklist Before Release

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
python scripts/check-secrets.py
```

For package releases, also verify package contents with a dry run and attach checksums for native binaries.

## Questions?

Join the Discord: https://discord.gg/opencoven

## Work tracking

Track remaining work, ownership, dependencies, and delivery evidence in GitHub
issues. See [Work tracking](docs/work-tracking.md) for the issue/worktree/claim
workflow and migration receipt.
