---
summary: "Release flow for @opencoven/cli and platform packages."
description: "Operator runbook for releasing Coven to npm and GitHub Releases: OIDC setup, signed-tag publication, deterministic assets, provenance checks, and recovery."
source_adjacent_reason: "Tracks release automation and artifact verification implemented in this repository."
read_when:
  - Cutting a release
title: "Releasing Coven to npm and GitHub Releases"
---

Coven publishes the `@opencoven/cli` wrapper and its four native platform packages (`@opencoven/cli-macos`, `@opencoven/cli-macos-x64`, `@opencoven/cli-linux-x64`, `@opencoven/cli-windows`) automatically from the **Release npm packages** GitHub Actions workflow.

The release is **driven by a signed git tag**. No `workflow_dispatch`, no manual approval click, no long-lived npm token: a maintainer runs `git tag -s vX.Y.Z` + `git push`, and the workflow verifies the tag signature, requires the canonical `PR gate` to have succeeded on the exact tagged commit's `main` push, runs the full release gate matrix, dry-runs, then publishes using **npm trusted publishing over GitHub Actions OIDC**, attaching a provenance attestation to every package.

Source package versions stay `0.0.0` in the repo. The published version comes from the tag name (`v0.0.17` → `0.0.17`) and is stamped into the wrapper and native packages at publish time by `scripts/publish-npm.mjs`.

## Qualify desktop compatibility before signing

The CLI release owner checks out the exact proposed commit and runs `python3 scripts/check-chat-release.py "$TAG" --describe` with Python 3.11+ and authenticated GitHub CLI read access. This prints the contract for the candidate, the most recently published stable Chat and the most recently published Chat preview when available. It includes the Threads revision, daemon protocol and engine lock digest. Description alone grants no approval.

The Chat maintainer qualifies the packaged desktops against this candidate on disposable profiles. Record platform builds and checksums, fresh onboarding, previous and current databases, a populated migration and reopening by each distributed client, matching and stale daemons, engine selection, conflicting CLI paths and conversation continuity after restart. Include the active installer pins, support diagnostics and offline recovery. A client which explicitly stops before opening an incompatible runtime needs a tested compatible fallback. A failure such as the 0.5.2 reader rejecting a 0.5.3 audit store blocks qualification.

If a reader cannot reopen the resulting store, ship a compatible reader and daemon transition first. Keep writers on the existing format until supported consumers can read the new format. Communicate the minimum client, restart and backup requirements and downgrade limits before enabling writes. Never roll back a migrated database by installing an older binary. Pause distribution and prepare a forward fix if the transition fails.

After successful tests, submit a reviewed JSON file to OpenCoven/chat main under `docs/cli-qualification/<full-cli-commit>.json`. Set `contract` to the entire printed object, `evidence` to the GitHub issue, PR or Actions run URL holding the results, and `passed` to an object with boolean true for each of `migration`, `daemon`, `engine`, `onboarding` and `continuity`. Reviewers verify the linked evidence. Automation verifies the reference format and exact contract, and cannot assess the substance of a human report.

Run `python3 scripts/check-chat-release.py "$TAG"` from the same commit before signing. Missing records, unavailable GitHub metadata or drift stop the npm release gate, npm publication and GitHub release verification. Requalify changed inputs through Chat review before retrying. If npm has already published, retain its immutable versions and follow the existing GitHub reconciliation process. Each subsequent Chat installer pin change still requires independent asset and desktop qualification.

## One-time setup (per package, per fresh npm publisher)

### Bootstrap a new native package

Trusted publisher configuration is scoped to an existing npm package record. When a new native package such as `@opencoven/cli-macos-x64` has never been published, create that record first with a short-lived, package-scoped credential under a bootstrap version. npm assigns `latest` to an initial public publish even when the `bootstrap` dist-tag is requested, so complete the trusted-publisher setup and recovery before publishing a wrapper that can select the bootstrap artifact.

Build the Intel macOS binary from the audited recovery checkout, export the short-lived granular token as `NPM_GRANULAR_TOKEN`, then publish only the bootstrap artifact:

```bash
NPM_CONFIG_TAG=bootstrap \
COVEN_NPM_VERSION=0.0.0-bootstrap.1 \
NODE_AUTH_TOKEN="$NPM_GRANULAR_TOKEN" \
node scripts/publish-npm.mjs --target=macos-x64 --skip-build --publish --skip-wrapper
```

This only creates the npm package record. Do not publish a production version or publish the wrapper before recovery replaces the bootstrap artifact with the OIDC-published production version, and revoke the temporary credential immediately after the bootstrap publish succeeds.

After every package already has an npm record, configure trusted publishing for every package. With npm 11.16 or newer, an authenticated publisher can configure it from the CLI:

```sh
npm trust github @opencoven/cli --repository OpenCoven/coven --file release-npm.yml --allow-publish --yes
npm trust github @opencoven/cli-macos --repository OpenCoven/coven --file release-npm.yml --allow-publish --yes
npm trust github @opencoven/cli-macos-x64 --repository OpenCoven/coven --file release-npm.yml --allow-publish --yes
npm trust github @opencoven/cli-linux-x64 --repository OpenCoven/coven --file release-npm.yml --allow-publish --yes
npm trust github @opencoven/cli-windows --repository OpenCoven/coven --file release-npm.yml --allow-publish --yes
```

Leave the environment unset (`no environment`). Each package should list `OpenCoven/coven` as the source repository and `release-npm.yml` as the workflow file. Verify the result with `npm trust list <package>`; for example:

```sh
npm trust list @opencoven/cli-macos-x64
```

The npm website exposes the same configuration:

For each of `@opencoven/cli`, `@opencoven/cli-macos`, `@opencoven/cli-macos-x64`, `@opencoven/cli-linux-x64`, `@opencoven/cli-windows`:

1. Sign in to npmjs.com as an account with publish rights on `@opencoven`.
2. Open the package settings page (e.g. `https://www.npmjs.com/package/@opencoven/cli/access`).
3. Under **Trusted Publishers → Add a new trusted publisher**, choose **GitHub Actions** and fill in:
   - **Organization or user**: `OpenCoven`
   - **Repository**: `coven`
   - **Workflow filename**: `release-npm.yml`
   - **Environment name**: leave blank (the workflow no longer uses a GitHub environment for the publish step).
4. Save.

Once all five packages are configured, the legacy `NPM_ACCESS_TOKEN` secret on the `npm-publish` GitHub environment is no longer needed and should be deleted as the final step of cutover so it cannot be reused to bypass OIDC:

```sh
gh secret delete NPM_ACCESS_TOKEN --env npm-publish --repo OpenCoven/coven
```

You can leave the `npm-publish` environment itself in place or remove it — the new workflow does not reference it.

### Trusted release signers

`.github/release-signers.json` pins who may sign a release tag. Each entry
names a GitHub login, that account's numeric user id, and the id of one SSH
signing key registered on it. No key material is committed: the verifier reads
the public key from `GET /users/<login>/ssh_signing_keys` at release time and
refuses when the key id is gone, the login now belongs to a different user id,
or the key type differs from the pin. GitHub signing keys cannot be edited in
place, so the id pins exactly one key.

One account may pin multiple distinct registered keys during rotation. The verifier records the key whose fingerprint actually verified the tag, regardless of entry order, and rejects duplicate key IDs or ambiguous public-key attribution. Removing one key revokes it without removing the account's other keys; the actual signing key must remain pinned at both the tagged commit and current `main`.

The release tag must verify against the pins at the tagged commit **and** at
the current tip of `main`:

- To add a signer, land the new entry on `main` through a reviewed pull
  request, then tag a commit that contains it.
- To revoke a signer, remove the entry on `main`. Every tag not yet released
  stops verifying immediately, even if its own commit still pins the key.

Find a key's id with `gh api users/<login>/ssh_signing_keys --jq '.[] | {id, title}'`.
The signer pins apply to `release-npm.yml` and `release-crates.yml`. They
replace the `NPM_RELEASE_ALLOWED_SIGNERS` repository variable, which nothing
reads any more. Delete it, and the older unused `NPM_RELEASE_SIGNERS`, once
this change is released:

```sh
gh variable delete NPM_RELEASE_ALLOWED_SIGNERS --repo OpenCoven/coven
gh variable delete NPM_RELEASE_SIGNERS --repo OpenCoven/coven
```

The verifier runs from the workflow at the tagged commit, as every release job
does. What stops a tag on an unmerged commit from running a modified gate is
the release-tag creation ruleset, which only repository administrators can
bypass.

### Pinned actions and toolchains

Nothing a release or `PR gate` runs may move without a change to this
repository:

- Every action is pinned to a full commit SHA with a `# <ref>` comment, and
  `.github/actions-lock.json` records which tag or branch each SHA came from.
- `rust-toolchain.toml` pins the exact Rust release; every
  `dtolnay/rust-toolchain` step passes the same version.
- `.node-version` pins Node, and with it the bundled npm that publishes; every
  job that runs `node` installs it through `actions/setup-node`.

`node scripts/check-action-pins.mjs check` enforces all three offline and runs
in `Policy guard`. `node scripts/check-action-pins.mjs verify-remote` asks
GitHub whether each locked SHA is still what its tag names, or is still
contained in its branch. To bump an action, or to land a Dependabot bump (whose
pull request fails `Policy guard` until the lock agrees), put the new SHA and
its `# <tag>` comment on every `uses:` line for that action, then run
`node scripts/check-action-pins.mjs update`. It verifies each changed pin
against GitHub and rewrites `.github/actions-lock.json`, or changes nothing
and says why. Commit the lock with the workflows.

## Cut a release

### Preflight

1. Confirm `main` CI is green for the exact commit you intend to release. The
   tag workflow independently verifies the `CI` push run and its `PR gate` job
   through the GitHub API; a green ancestor, pull-request-only run, missing
   result, or skipped/cancelled/failed gate is refused.
2. Run the local pre-publish smoke test from a clean checkout:
   ```sh
   node scripts/test-cli-prepublish.mjs
   ```
   This re-runs the secret-guard scan, the `publish-npm.mjs` unit tests, a full `npm publish --dry-run`, and a tarball pack + install that confirms the wrapper resolves and starts the native binary.
3. Check the current `latest` tag on npm so you pick a strictly-higher version:
   ```sh
   npm view @opencoven/cli version
   ```
4. Confirm the changelog and any README / brand updates have already landed on `main`.

### Certification packet

Produce the redacted certification report for every supported built-in harness against the exact commit you intend to tag. Set `COVEN_RELEASE_CANDIDATE_BIN` to the absolute path of that freshly built candidate binary (`coven.exe` on Windows), and invoke that same file for every report. A globally installed `coven` can identify an older release even when the current checkout is correct. Each report is a one-provider artifact and the destination must not already exist:

```sh
COVEN_RELEASE_CANDIDATE_BIN=/absolute/path/to/candidate/coven
mkdir -p cert
"$COVEN_RELEASE_CANDIDATE_BIN" setup codex   --verify-only --report-json cert/codex.json
"$COVEN_RELEASE_CANDIDATE_BIN" setup claude  --verify-only --report-json cert/claude.json
"$COVEN_RELEASE_CANDIDATE_BIN" setup copilot --verify-only --report-json cert/copilot.json
```

Create the destination directory first: publication is fail-if-exists on the
report file itself, but Coven does not create parent directories, so a missing
`cert/` fails the command.

Verification requires an interactive terminal and explicit network/cost
consent, so this cannot run in CI — it is an operator step on a machine with
all three providers authenticated. Run non-interactively, the command exits
nonzero and writes no report.

Each report must show `"completed": true` and a `candidate_commit` equal to the
commit being tagged:

```sh
jq -r '"\(.harness) \(.completed) \(.candidate_commit)"' cert/*.json
```

`candidate_commit` is baked into the binary at build time, so a report whose
value does not match the release commit was produced by a different build and
does not certify this release. Reports are success-only and published
atomically; if verification fails, no file appears and the CLI exits nonzero.

Keep the packet with the release record. It contains only `harness`,
`cli_version`, `platform`, `candidate_commit`, `duration`, `exit_class`, and
`completed` — no output, account data, tokens, or private paths — so it is safe
to retain and share.

### Tag and push

Release tags are **immutable**. A pushed release tag is never moved, deleted,
recreated, or reused for different content, and a version that has been
published to npm is never republished. Every recovery path in this document
bumps forward to a new version instead. This is not a style preference: the
tag is the object that the npm provenance attestation, the GitHub Release, and
the certification packet all attest to, so moving it silently invalidates all
three.

The tag must be **annotated and cryptographically signed**. Lightweight tags (`git tag vX.Y.Z`) are refused by the workflow.

The annotation is the release record: it becomes the GitHub Release body,
which is Coven's per-version changelog. Its subject line must be exactly
`Coven vX.Y.Z`, and it must carry release notes below that line, including
known risks and migration steps when they matter. A tag with only a title is
refused before anything is published.

```sh
git fetch origin main
git checkout main
git pull --ff-only
git tag -s v0.0.17 -F release-notes.md   # first line: Coven v0.0.17, then a blank line and the notes
git push origin v0.0.17
```

That single push is the entire release. The workflow takes over from there.

### What the workflow does

1. **Release gates** — `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test --workspace --locked`, `python3 scripts/check-secrets.py`.
2. **Verify signed release tag** — `scripts/verify-release-tag.mjs` confirms the pushed ref is an annotated tag (not lightweight), that GitHub's ref and tag object agree with the local tag, that GitHub has cryptographically verified the signature (`.verification.verified == true`), and that the tagged commit is contained in `origin/main`. The signature must also come from a [trusted signer](#trusted-release-signers) pinned at both the tagged commit and the current tip of `main`. The signer, key fingerprint and pin-file digests are retained in `release-tag-verification.json` beside the source-acceptance receipt. Any other state aborts the release.
3. **Verify exact-source acceptance** — resolves the tagged commit and requires
   exactly one matching `CI` workflow run from a `main` push at that SHA.
   That run must have completed successfully, and its stable `PR gate` job
   from the selected run attempt must be completed with conclusion
   `success`. The verifier reads every Actions result page and refuses missing,
   inconsistent, truncated, or unsearchably large pagination evidence. The
   workflow records the run, attempt, required job, tag object, and candidate
   commit in the retained
   `coven-release-source-acceptance-vX.Y.Z` JSON artifact.
4. **Build platform binaries** — matrix builds the release binary for `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, and `x86_64-pc-windows-msvc`, then uploads each as an artifact.
5. **npm publish dry-run** — repacks the wrapper and native packages at the tag version and runs `npm publish --dry-run` for each. This is the same code path as the real publish minus the registry write, so a failure here means the real publish would also fail.
6. **Authorize publication** — immediately before the first registry write,
   in the publish job itself, `scripts/authorize-release-publication.mjs`
   decides again from fresh reads, because the build matrix takes long enough
   for the preflight to go stale. It refuses unless every control passes:
   - the tag re-verifies, signer pins at the current `main` tip included, and
     still names the tag object and commit the builds started from;
   - the exact-source `CI` run still passed `PR gate`;
   - live protection satisfies [release governance](release-governance.md)
     under the policy at the tagged commit and on `main`, read with
     `RELEASE_GOVERNANCE_READ_TOKEN`;
   - the version is on the [supported release line](#support-state) and every
     package is a supported surface;
   - no package already has the version, and it is newer than every package's
     current `latest`;
   - the source manifests still carry their `0.0.0` placeholders;
   - every native binary embeds the tagged commit and version, and the Linux
     binary reports `coven vX.Y.Z`;
   - the annotation is titled `Coven vX.Y.Z` and has notes.

   The `coven-release-publication-authorization-vX.Y.Z` artifact records
   every control and its evidence, refused or not. The publish job holds the
   `coven-release-channel` concurrency group, so two tags never publish at
   once.
7. **npm publish** — authenticates via GitHub Actions OIDC (`permissions: id-token: write`), then runs `npm publish --provenance --access public` for the four native packages and the wrapper. Each published tarball gets a provenance attestation linking it to this exact workflow run and commit SHA, visible on each package's npm page.
8. **Automations contract bundles** — starting with `v0.4.4`, rebuilds both
   `spec/coven-automations/v1/` and the separately advertised
   `spec/coven-automations/authority/v1/` companion profile from the exact
   tagged commit into deterministic source-bound bundles. Each embedded
   manifest records every contract file digest and a commit-independent
   `contractContentSha256`. The authority bundle never replaces or relabels the
   base bundle. GitHub-only recovery of older tags preserves their original
   four-archive-plus-checksum asset contract.

### Exact-source checkpoint boundary

The source-acceptance artifact records the preflight observation before release
builds. The publication authorization repeats that lookup, with the tag,
protection, support and registry checks, immediately before registry writes.
Neither is the final publication receipt: they contain no registry outcome or
channel reconciliation.

The required source check is currently the versioned `PR gate` name in
`scripts/package-github-release.mjs`; the verifier does not discover repository
required checks dynamically. Changing that policy requires updating the
verifier and its workflow-contract tests together. A green pull-request run
does not replace the required `main` push run for the actual tagged commit.
The preflight applies to tagged sources containing this workflow change;
merging it does not retrofit older tags or their release workflows.

[Issue #805](https://github.com/OpenCoven/coven/issues/805) also requires
administrator enforcement, required pull-request review, protected release-tag
governance, explicit break-glass evidence, release-channel synchronization, and
a durable final receipt with publication and artifact outcomes. Passing this
source preflight does not establish those controls or authorize a release.
[Release governance](release-governance.md) defines the branch, tag, and
repository policy, and the check that compares live protection against it.

### Support state

`.github/release-support.json` decides what may be published. It names the
supported release line and gives every npm package a state: `supported`,
`support-disabled`, or `security-blocked`, the last two with a reason and an
issue link. `scripts/publish-npm.mjs` and the publication authorization both
refuse a package that is not `supported`, whatever the package-set metadata
in the script lists. A blocked surface comes back only by changing this file
in a reviewed pull request.

Coven has no long-term support before 1.0, so a release must be on the
supported line: a patch to an older minor line is refused. To open a new
line, change `supportedReleaseLine` and the supported release family in
`SECURITY.md` in the same pull request. A test keeps the two in step. Then
tag the first release of the new line.

### Postflight

```sh
npm view @opencoven/cli version dist-tags
npm view @opencoven/cli-macos version dist-tags
npm view @opencoven/cli-macos-x64 version dist-tags
npm view @opencoven/cli-linux-x64 version dist-tags
npm view @opencoven/cli-windows version dist-tags
```

All five should now show the tag's version as `latest`. The package pages on npmjs.com should display a **"Provenance"** badge with a link back to the GitHub Actions run.

After the npm workflow succeeds, **Publish GitHub Release** (`.github/workflows/release-github.yml`) runs automatically from the default-branch workflow code. It refuses to touch GitHub Releases until it re-verifies the successful source npm workflow run through the GitHub API, confirms the signed annotated tag still resolves to that exact commit on `origin/main`, and proves all five npm packages have trusted-publisher / SLSA provenance tied to `https://github.com/OpenCoven/coven`, `.github/workflows/release-npm.yml`, `refs/tags/vX.Y.Z`, the tagged commit, and the source workflow run attempt. Its signature-audit preflight also rebuilds a throwaway consumer `package-lock.json` and rejects any final lock whose root dependency set is not exactly those five canonical packages at the tag version. After the four artifact downloads complete, it rechecks that the latest run attempt still equals the selected `source_run_attempt`; if a rerun started during download, the workflow fails closed before packaging or any GitHub Release mutation. Existing Releases are only accepted when the tag, title `Coven vX.Y.Z`, and `prerelease=false` already match, and the release reports whether it is a draft. Only then does it package deterministic archives and reconcile the matching GitHub Release.

The workflow runs as two jobs. `verify-release` holds only read permissions.
It does everything above, then, for tags whose source carries
`scripts/release-receipt.mjs`:

- re-verifies the signed tag and the exact-source `CI` run again;
- checks live protection against [release governance](release-governance.md);
- requires the npm run's publication authorization;
- builds the CycloneDX SBOM from the tagged source;
- builds the release receipt.

`publish-release` is the only job that can write, and it shares the
`coven-release-channel` concurrency group with npm publication. It:

1. attests every asset;
2. creates the release as a **draft**, or resumes the existing draft;
3. uploads and digest-checks every asset, the receipt included;
4. re-checks the tag;
5. publishes;
6. reads the release back and requires GitHub to report it immutable;
7. reconciles every channel against the receipt;
8. attests that reconciliation with the receipt as its subject.

The workflow creates or repairs one GitHub Release titled `Coven vX.Y.Z` using the signed tag annotation notes, with exactly these assets:

- `coven-vX.Y.Z-macos-aarch64.tar.gz`
- `coven-vX.Y.Z-macos-x64.tar.gz`
- `coven-vX.Y.Z-linux-x64.tar.gz`
- `coven-vX.Y.Z-windows-x64.zip`
- `coven-automations-v1-contract-<tagged-commit>.tar.gz`
- `coven-automations-authority-v1-contract-<tagged-commit>.tar.gz`
- `coven-vX.Y.Z-sbom.cdx.json` — the CycloneDX 1.5 dependency inventory: every
  package `Cargo.lock` resolves (a superset of what each binary links), with
  checksums or pinned commits, the pinned engine's archive digests, and the
  locked build actions
- `coven-vX.Y.Z-release-receipt.json` — the final release record, described
  below
- `SHA256SUMS`

`SHA256SUMS` contains exactly four lexically ordered entries naming only the
four native archive filenames. Both Automations contract bundles are verified
separately through their embedded `manifest.json`; neither is added to
`SHA256SUMS`. The GitHub Release is the public binary/checksum surface; npm
provenance remains the package-integrity surface.

### The release receipt

`coven-vX.Y.Z-release-receipt.json` (`coven.release-receipt`, schema 1) binds
everything the release produced:

- **source:** commit, tag object, and the signer verification with its pin
  digests;
- **checks:** the exact-source `CI` result observed before registry writes and
  again before GitHub publication;
- **protection:** the governance snapshot digests and per-control results from
  both points;
- **cleanliness:** the metadata and artifact controls from the publication
  authorization, plus that record's own digest;
- **npm:** every package's integrity, shasum, tarball, and provenance
  references;
- **GitHub:** every asset's SHA-256 and size, and the SBOM's identity;
- **toolchains and channels:** the versions that built and published, npm's
  `latest`, the supported line, and the release-notes digest;
- **recovery:** the recovery decision.

The builder refuses to write a receipt when any of that evidence disagrees
about the tag object or commit, or when the npm publication was not
authorized. It also refuses when live protection no longer matches policy or
npm does not serve the version.

Because the receipt is uploaded to the draft before publication, publishing
the immutable release locks it. The reconciliation that follows is attested
with predicate type `https://opencoven.ai/attestations/release-reconciliation/v1`
and the receipt as its subject. It checks that the release is published and
immutable, that every served asset is byte-identical to the receipt (the
receipt included), that the tag is unchanged, that the published notes are
the authorized annotation (v0.4.1, v0.4.4, and v0.4.6 through v0.4.9 also
published the raw SSH signature block GitHub's tag API appends; it is now
stripped), that npm
and GitHub `latest` are current or superseded by a later release, and that
the support line still covers the version. Verify both records from a checkout:

```sh
gh release download vX.Y.Z --repo OpenCoven/coven --pattern 'coven-vX.Y.Z-release-receipt.json'
gh attestation verify coven-vX.Y.Z-release-receipt.json --repo OpenCoven/coven
gh attestation verify coven-vX.Y.Z-release-receipt.json --repo OpenCoven/coven \
  --predicate-type https://opencoven.ai/attestations/release-reconciliation/v1
```

Download the published assets and verify the checksums actually match, rather
than trusting that the file exists:

```sh
gh release download vX.Y.Z --repo OpenCoven/coven --dir release-check
cd release-check && shasum -a 256 -c SHA256SUMS
```

`shasum -c` is macOS / Linux. On Windows PowerShell, compare hashes against the
same file explicitly:

```powershell
gh release download vX.Y.Z --repo OpenCoven/coven --dir release-check
cd release-check
Get-Content SHA256SUMS | ForEach-Object {
  $expected, $name = $_ -split '\s+', 2
  $actual = (Get-FileHash -Algorithm SHA256 $name.Trim()).Hash.ToLower()
  "$name $(if ($actual -eq $expected) { 'OK' } else { "FAILED ($actual)" })"
}
```

All four archives must report `OK`. This is the one checksum surface, so a
single mismatch fails the release regardless of what npm reports.

Verify the protocol asset is bound to the same commit as the immutable tag and
that every archived file, recorded size/digest, and the aggregate content
digest match. Use the protocol bundle SHA-256 recorded in the release workflow
log and release evidence packet; do not derive the expected value from the
download being verified:

```sh
TAG_COMMIT="$(git rev-list -n 1 vX.Y.Z)"
PROTOCOL_BUNDLE="coven-automations-v1-contract-${TAG_COMMIT}.tar.gz"
EXPECTED_PROTOCOL_SHA256="<64-character SHA-256 from the release evidence>"
gh release download vX.Y.Z \
  --repo OpenCoven/coven \
  --pattern "$PROTOCOL_BUNDLE" \
  --dir release-check
node scripts/package-automations-protocol.mjs verify \
  --bundle "release-check/$PROTOCOL_BUNDLE" \
  --source-commit "$TAG_COMMIT" \
  --sha256 "$EXPECTED_PROTOCOL_SHA256"
```

The verifier refuses malformed or non-normalized archives, unsafe or duplicate
paths, missing or extra contract files, source-commit drift, and any bundle,
file, size, or aggregate content-digest mismatch. The SDK and Cave release
canaries must consume this downloaded archive and its recorded SHA-256. Reading
`spec/coven-automations/v1/` from a source checkout does not certify the
released artifact.

### Verify a fresh consumer install

The dry-run and packed smoke prove the artifacts *build*; only a real install
from the registry proves what a user actually gets. Do this in an environment
that has never had Coven installed — a container, a fresh VM, or a throwaway
user account — because a stale global install on `PATH` will shadow the new one
and make a broken release look fine:

```sh
npm install -g @opencoven/cli@X.Y.Z
coven --version         # must print X.Y.Z
coven doctor            # exits 1 with setup guidance on a bare machine
```

Confirm the `coven` you just ran is the only one on `PATH`. More than one
result means you are not testing the version you installed, and you must
resolve that before trusting any other result in this section:

```sh
which -a coven                     # macOS / Linux
```

```powershell
Get-Command coven -All             # Windows PowerShell
```

Verify the install is provenance-backed and resolved to the expected packages:

```sh
npm audit signatures
npm ls -g --depth 1 @opencoven/cli
```

Expect exactly two entries: the `@opencoven/cli` wrapper and the one native
package matching the current platform (for example `@opencoven/cli-macos` on
Apple silicon), both at `X.Y.Z`. A native package for a *different* platform, a
version mismatch between wrapper and native, or a missing native package are
each a failed release — not a cosmetic difference. All five packages are never
installed together on one machine; they are selected per platform.

Repeat on each platform you can reach. The `npm-onboarding` CI matrix covers
packed tarballs on all four targets, but it never installs from the public
registry, so this step is the only check of the real dist-tag resolution and
optional-dependency selection a user experiences.

### Confirm the certification packet

Re-check the preflight certification reports against what actually shipped:

```sh
jq -r '"\(.harness) \(.cli_version) \(.completed) \(.candidate_commit)"' cert/*.json
git rev-list -n 1 vX.Y.Z
```

Every report's `candidate_commit` must equal the commit the tag resolves to,
and every `completed` must be `true`. A mismatch means the packet certifies a
different build than the one published, and the packet must be regenerated
against the released commit before the release is considered closed out. File
the reports with the release record alongside the checksum verification above.

### Recover GitHub Release assets without touching npm

The automatic workflow starts as soon as the npm workflow finishes, and npm
serves a just-published version a few minutes later. Its provenance check
therefore retries HTTP 404, 429 and 5xx registry responses with backoff for up
to 15 minutes before refusing; any other response refuses immediately. v0.4.4,
v0.4.6 and v0.4.7 each failed on that 404 before the wait existed.

If the automatic GitHub-only workflow fails after the npm publication succeeded, rerun **Publish GitHub Release** with **Run workflow** / `workflow_dispatch` from the default branch and provide:

- `release_tag`: the immutable signed tag (`vX.Y.Z`)
- `source_run_id`: the successful **Release npm packages** run ID for that tag
- `source_run_attempt`: the exact successful **Release npm packages** run attempt for that run ID

To collect the recovery inputs safely:

1. Open the successful **Release npm packages** run for `vX.Y.Z` in the GitHub Actions UI, or list recent runs and copy the run ID shown there.
2. Query that run's immutable metadata and copy **both** the run ID and run attempt:
   ```sh
   gh api /repos/OpenCoven/coven/actions/runs/<source_run_id> \
     --jq '{release_tag: .head_branch, source_run_id: .id, source_run_attempt: .run_attempt, conclusion: .conclusion}'
   ```
3. Confirm the output still shows `release_tag: "vX.Y.Z"` and `conclusion: "success"`, then pass all three values into the recovery dispatch.

The recovery path is deliberately narrow:

- A missing GitHub Release may be created, always as a draft, and a draft left
  by a failed run is resumed rather than duplicated.
- A missing canonical asset may be uploaded to a draft, or to a published
  release from before immutable releases. A **published immutable release is
  never repaired**: a missing or mismatched asset there fails closed, and the
  release bumps forward to a new version.
- A canonical asset that already exists is streamed to a local file and hash-checked first; it is skipped only on an exact byte match.
- Any mismatched canonical asset or any extra/renamed asset fails closed. The workflow never overwrites GitHub assets automatically, never moves or reuses the tag, and never republishes npm.
- The workflow rechecks the latest run attempt once before download and once again after all downloads. If either check sees a newer attempt than the supplied `source_run_attempt`, recovery fails closed before packaging or mutation because `actions/download-artifact` is keyed only by run ID. In that case, use the newer successful run's ID/attempt pair instead of reusing the old attempt.

When a mismatch blocks recovery of a draft or of a pre-immutability release, record **the observed hash, the expected hash, and the reason** in the release log or incident notes. Then delete **only** the mismatched GitHub asset through an audited operator action (for example the GitHub UI or `gh release delete-asset ...`), and rerun the GitHub-only workflow with the same immutable tag plus the same source run ID/attempt pair. Do not delete matching assets, do not retag, and do not rerun the npm publish workflow for the same version.

### Recover a partial npm publication

Bump forward. There is no recovery-release path, and there deliberately is not
one: a recovery tag re-published an already-tagged version through a second,
weaker gate — it skipped the `origin/main` ancestry check that every other
release must pass, and it accepted a commit that had never landed on `main`.

npm forbids overwriting a published version, so a partial publish is never
repaired in place. Inspect the failed job, land the fix on `main` through the
normal review path, then push a new patch-bumped signed tag:

```sh
git fetch origin main --tags
git switch main
git pull --ff-only origin main
git tag -s vX.Y.Z+1 -m "Release vX.Y.Z+1"
git push origin vX.Y.Z+1
```

The skipped version keeps whichever packages already published; they are
superseded by the new version and the wrapper never points at the incomplete
set. Never move or reuse a release tag.

If the failure was a missing npm package record — a brand-new native package
such as `@opencoven/cli-macos-x64` — create that record with the bootstrap
procedure above and configure its trusted publisher before the next tag.

## Recovering from a refused release

### Tag was lightweight, not signed, or signed with a key GitHub does not recognise

`verify-tag` fails with one of:

- `Refusing to release: vX.Y.Z is a lightweight tag` — leave the refused tag in place and push a signed tag for the next patch version:
  ```sh
  git tag -s v0.0.18 -m "Coven v0.0.18"
  git push origin v0.0.18
  ```
- `Tag vX.Y.Z does not have a GitHub-verified signature (reason=...)` — the signing key isn't registered against your GitHub account. Add it under [GitHub → Settings → SSH and GPG keys → Signing keys](https://github.com/settings/keys), then push a signed tag for the next patch version.
- `vX.Y.Z is not signed by a trusted signer in .github/release-signers.json` — the key is registered on GitHub but not pinned, or its pin was removed on `main`. Sign with a pinned key, or [add the key's pin](#trusted-release-signers) through a reviewed pull request first, then push a signed tag for the next patch version.

Release tags cannot be moved or deleted once the tag rulesets in
[release governance](release-governance.md) are applied, and deleting one is a
break-glass action. A refused tag never published anything, so bumping forward
loses nothing.

### Build matrix failure on a single platform

The platform matrix uses `fail-fast: false`, so the other targets still attempt to build. Look at the failed job's logs, fix the cause on `main`, and push a new signed tag with a bumped patch number.

If GitHub never assigned a runner (`The job was not acquired by Runner`), there is nothing to fix. Wait for Actions to recover, then re-run the failed jobs on the same tag with `gh run rerun <run-id> --failed`. Publication authorization repeats its checks from fresh reads, and nothing reaches the registry before it passes.

### Publication authorization refused

The `coven-release-publication-authorization-vX.Y.Z` artifact names each control that failed. Nothing has been published at that point, and a re-run repeats the same decision unless a live control changed. Fix the cause on `main`, then push a new signed tag with a bumped patch number. Leave the refused tag in place, and certify the new commit, because the old packet names a different one.

A packaging-related PR smokes the Linux package only. The merge queue then builds the queue commit, which is the commit that lands, on Linux, Windows and `macos-15-intel`, and `PR gate` refuses the entry if any of the three is skipped or fails. On a push to `main`, all four native onboarding jobs must pass. The smoke checks the full commit literal and compares the installed native executable with the built executable by SHA-256. The job log records both identities and the native tarball digest.

Before tagging, require the successful main push run for the intended SHA. The tag workflow builds new binaries with the release version and checks the tagged SHA and version on those artifacts immediately before publication.

### Dry-run shows a version conflict

`npm publish --dry-run` returns an error like *"previously published version X is higher than the new version Y"*. The tag is below the registry's current `latest`. Leave it in place and push a signed tag above `latest`.

### Real publish fails with `403 Forbidden` (or anything OIDC-related)

If the publish job authenticated cleanly under the old NPM_TOKEN model but now fails on OIDC, the trusted-publisher configuration is missing or scoped to the wrong workflow. Re-check the npmjs.com trusted-publisher settings for the failing package: **Organization/User = `OpenCoven`**, **Repository = `coven`**, **Workflow filename = `release-npm.yml`**, **Environment = blank**. The workflow filename and environment must match exactly — even a `releases-npm.yml` typo will cause npm to refuse the OIDC handshake.

## Emergency manual publish (last resort)

The new workflow does not expose a manual publish path. If you ever need to publish without going through CI (broken Actions runners, npm trusted-publishing outage, etc.):

1. Cut a signed tag locally as above so the artifact you publish is reproducible.
2. Build the native binaries:
   ```sh
   cargo build --release --package coven-cli --target aarch64-apple-darwin
   cargo build --release --package coven-cli --target x86_64-apple-darwin
   cargo build --release --package coven-cli --target x86_64-unknown-linux-gnu
   cargo build --release --package coven-cli --target x86_64-pc-windows-msvc
   ```
3. Authenticate to npm with a freshly issued, narrowly-scoped granular token that covers all five packages (delete it immediately after).
4. Run `scripts/publish-npm.mjs --publish` for each target with `COVEN_NPM_VERSION` set to the tag version. The script's fallback path accepts `NPM_TOKEN` / `NODE_AUTH_TOKEN` when OIDC is not detected.
5. Publish the wrapper last, after all native packages are live, so users do not see a wrapper that points at native packages that don't yet exist at that version.
6. Revoke the temporary token.

Manually-published releases are not provenance-attested; document why the manual path was needed in the next release notes.
