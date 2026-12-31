import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import {
  INSTALLED_CLAUDE_QUALIFICATION_CONTRACT,
  QUALIFICATION_SELECTOR_CONTRACTS,
  extractFencedShellBlocks,
  extractLogicalShellLines,
  findStaleCovenBinTestCommands,
  isStaleCovenBinTestCommand,
  validateInstalledClaudeSnippet,
  validateQualificationDoc
} from './cli-qualification-selectors.mjs';

const coreGuideDocs = [
  {
    path: 'docs/development/cli-core-functionality.md',
    required: [
      'Command ownership',
      'Access contract',
      'coven doctor --json',
      'coven daemon status --json',
      'coven help --all --json',
      '"schemaVersion": 1',
      'docsUrl',
      'scripts/export-cli-help-contract.mjs'
    ]
  },
  {
    path: 'docs/guides/index.md',
    required: ['/guides/core-access', '/guides/session-operations', '/guides/automation-json', '/guides/multi-agent-worktrees', '/guides/troubleshooting-core-access']
  },
  {
    path: 'docs/guides/core-access.md',
    required: ['coven doctor', 'coven daemon start', 'coven run codex', 'coven sessions']
  },
  {
    path: 'docs/guides/session-operations.md',
    required: ['coven sessions --plain', 'coven attach', 'coven archive', 'coven sacrifice']
  },
  {
    path: 'docs/guides/automation-json.md',
    required: ['coven doctor --json', 'coven daemon status --json', 'coven sessions --json', 'coven help --all --json', 'schemaVersion']
  },
  {
    path: 'docs/guides/multi-agent-worktrees.md',
    required: ['coven wt', 'coven claim acquire', 'coven hooks install']
  },
  {
    path: 'docs/guides/troubleshooting-core-access.md',
    required: ['COVEN_HOME', 'coven daemon status', 'coven doctor']
  }
];

function readRepoFile(path) {
  return readFileSync(new URL(`../${path}`, import.meta.url), 'utf8');
}

function escaped(phrase) {
  return phrase.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function assertNotStub(text, path) {
  assert.doesNotMatch(text, /^Stub\s+(?:--|—)\s+fill in\b/im, `${path} must not be a stub`);
}

test('CLI docs guard rejects ASCII and em-dash stub markers', () => {
  for (const stub of ['Stub -- fill in.', 'Stub — fill in. Add the command details here.']) {
    assert.throws(() => assertNotStub(stub, 'fixture'), /fixture must not be a stub/);
  }
});

test('run permission policy remains local while the CLI index points canonical', () => {
  const commandReference = readRepoFile('docs/reference/cli.md');
  const runReference = readRepoFile('docs/reference/cli-run.md');

  assert.match(commandReference, /https:\/\/docs\.opencoven\.ai\/docs\/cli\b/);
  assert.match(runReference, /--permission <full\\\|read-only>/);
});

test('command ownership uses fully-qualified Coven commands', () => {
  const developerGuide = readRepoFile('docs/development/cli-core-functionality.md');

  for (const command of [
    'coven attach',
    'coven archive',
    'coven summon',
    'coven sacrifice',
    'coven kill',
    'coven status',
    'coven familiars',
    'coven skills',
    'coven memory',
    'coven research',
    'coven calls',
    'coven hub',
    'coven scheduler',
    'coven travel',
    'coven wt',
    'coven claim',
    'coven hooks',
    'coven patch',
    'coven pc',
    'coven logs',
    'coven vacuum'
  ]) {
    assert.match(developerGuide, new RegExp(escaped(command)), `command ownership must include ${command}`);
  }
});

test('parallel-work guide uses issue-keyed claim tokens', () => {
  const guide = readRepoFile('docs/guides/multi-agent-worktrees.md');

  for (const action of ['acquire', 'heartbeat', 'release']) {
    assert.match(guide, new RegExp(`coven claim ${action} issue-<N>`));
  }
});

test('prepublish smoke runs the CLI docs discovery guard', () => {
  const prepublish = readRepoFile('scripts/test-cli-prepublish.mjs');
  assert.match(prepublish, /scripts\/cli-docs-test\.mjs/);
  assert.match(prepublish, /scripts\/test-cli-prepublish-test\.mjs/);
  assert.match(prepublish, /scripts\/user-journey-e2e-test\.mjs/);
  assert.match(prepublish, /runPackagedUserJourney/);
});

test('canonical CLI docs are discoverable and local guide contracts remain concrete', () => {
  const readme = readRepoFile('README.md');
  assert.match(readme, /docs\/development\/cli-core-functionality\.md/);
  assert.match(readme, /https:\/\/docs\.opencoven\.ai\/docs\/cli\b/);
  assert.match(readme, /https:\/\/docs\.opencoven\.ai\/docs\/cli\/interactive\b/);

  const topLevelCli = readRepoFile('docs/reference/cli-coven.md');
  assertNotStub(topLevelCli, 'docs/reference/cli-coven.md');
  assert.match(topLevelCli, /## Usage/);
  assert.match(topLevelCli, /## Related/);
  assert.match(topLevelCli, /coven chat/);
  assert.match(topLevelCli, /coven setup \[<codex\\\|claude\\\|copilot\\\|all>\]/);

  for (const { path, required } of coreGuideDocs) {
    const text = readRepoFile(path);
    assertNotStub(text, path);
    assert.match(text, /## Related/, `${path} must link next steps`);
    for (const phrase of required) {
      assert.match(text, new RegExp(escaped(phrase), 'i'), `${path} must mention ${phrase}`);
    }
  }
});

test('setup reference documents verification consent, terminal ownership, and reports', () => {
  const setupReference = readRepoFile('docs/reference/cli-setup.md');

  for (const token of [
    'coven setup [<codex|claude|copilot|all>]',
    '--verify',
    '--verify-only',
    '--report-json <path>',
    'codex login',
    'claude auth login',
    'copilot login',
    'harness',
    'cli_version',
    'platform',
    'candidate_commit',
    'duration',
    'exit_class',
    'completed'
  ]) {
    assert.ok(setupReference.includes(token), `setup reference must include ${JSON.stringify(token)}`);
  }

  assert.match(setupReference, /explicit consent/i);
  assert.match(setupReference, /inherits stdin,\s+stdout, and\s+stderr/i);
  assert.match(setupReference, /non-TTY/i);
  assert.match(setupReference, /no machine JSON.*stdout/is);
  assert.match(setupReference, /fail-if-exists/i);
  assert.match(setupReference, /atomic/i);
  assert.match(setupReference, /redacted/i);
  assert.match(setupReference, /report mode is success-only/i);
  assert.match(setupReference, /do not redirect stdout or stderr/i);
  assert.match(setupReference, /fake harness/i);
  assert.match(setupReference, /CI\s+receives no real provider credentials/i);
  assert.match(setupReference, /operator-run ceremony/i);
});

test('qualification selector parser extracts fenced shell commands and detects stale --bin coven tests', () => {
  const sample = [
    '# Fixture',
    '',
    '```sh',
    '# comment line',
    'cargo build --locked -p coven-cli --bin coven',
    'cargo test --locked -p coven-cli --lib mobile_memory::recovery',
    'cargo test --locked -p coven-cli \\',
    '  --bin coven mobile_memory::attestation',
    '```',
    '',
    'Inline `cargo test -p coven-cli --bin=coven foo` and `cargo build -p coven-cli --bin coven`.'
  ].join('\n');

  const blocks = extractFencedShellBlocks(sample);
  assert.equal(blocks.length, 1);
  assert.deepEqual(extractLogicalShellLines(blocks[0]), [
    'cargo build --locked -p coven-cli --bin coven',
    'cargo test --locked -p coven-cli --lib mobile_memory::recovery',
    'cargo test --locked -p coven-cli --bin coven mobile_memory::attestation'
  ]);

  assert.equal(isStaleCovenBinTestCommand('cargo build --locked -p coven-cli --bin coven'), false);
  assert.equal(isStaleCovenBinTestCommand('cargo test --locked -p coven-cli --lib foo'), false);
  assert.equal(isStaleCovenBinTestCommand('cargo test --locked -p coven-cli --bin coven foo'), true);
  assert.deepEqual(findStaleCovenBinTestCommands(sample), [
    'cargo test --locked -p coven-cli --bin coven mobile_memory::attestation',
    'cargo test -p coven-cli --bin=coven foo'
  ]);

  const goodDoc = [
    '```sh',
    'cargo build --locked -p coven-cli --bin coven',
    'cargo test --locked -p coven-cli --lib measure_native_conversation_frames -- --ignored --nocapture',
    '```'
  ].join('\n');
  assert.deepEqual(
    validateQualificationDoc('fixture.md', goodDoc, {
      requiredCommands: [
        'cargo test --locked -p coven-cli --lib measure_native_conversation_frames -- --ignored --nocapture'
      ],
      preservedBuildCommands: ['cargo build --locked -p coven-cli --bin coven']
    }),
    []
  );

  const goodClaudeDoc = [
    '## Qualifying an installed Claude Code version on macOS',
    '',
    '```bash',
    '(',
    '  set -euo pipefail',
    '  scratch=$(mktemp -d)',
    '  cargo test --locked -p coven-cli --lib installed_claude_scoped -- --ignored --nocapture | tee "$scratch/result"',
    "  if ! grep -Fq 'test result: ok. 2 passed; 0 failed;' \"$scratch/result\"; then",
    '    exit 1',
    '  fi',
    ')',
    '```'
  ].join('\n');
  const validated = validateInstalledClaudeSnippet(goodClaudeDoc);
  assert.deepEqual(validated.errors, []);
  assert.ok(validated.snippet);
});

test('dev-verification installed Claude qualification uses the library selector and guards count', () => {
  const docPath = INSTALLED_CLAUDE_QUALIFICATION_CONTRACT.path;
  const doc = readRepoFile(docPath);
  const contract = QUALIFICATION_SELECTOR_CONTRACTS.find((entry) => entry.path === docPath);
  assert.ok(contract, `missing qualification contract for ${docPath}`);
  assert.deepEqual(validateQualificationDoc(docPath, doc, contract), []);

  const { snippet, errors } = validateInstalledClaudeSnippet(doc);
  assert.deepEqual(errors, []);
  assert.ok(snippet);
});

test(
  'documented installed Claude snippet accepts two passes and rejects zero, one, three, or cargo failure',
  {
    skip:
      process.platform === 'win32'
        ? 'installed Claude qualification snippet is a macOS/POSIX bash subshell'
        : false
  },
  (t) => {
    const doc = readRepoFile(INSTALLED_CLAUDE_QUALIFICATION_CONTRACT.path);
    const { snippet, errors } = validateInstalledClaudeSnippet(doc);
    assert.deepEqual(errors, []);
    assert.ok(snippet);

    const scratch = mkdtempSync(path.join(os.tmpdir(), 'coven-qual-snippet-'));
    t.after(() => rmSync(scratch, { recursive: true, force: true }));

    const runWithFakeCargo = (summaryLine, exitCode = 0) => {
      const binDir = mkdtempSync(path.join(scratch, 'bin-'));
      const argsFile = path.join(binDir, 'args.txt');
      const envFile = path.join(binDir, 'env.txt');
      const fakeCargo = path.join(binDir, 'cargo');
      writeFileSync(
        fakeCargo,
        [
          '#!/usr/bin/env bash',
          `printf '%s\\n' "$@" > ${JSON.stringify(argsFile)}`,
          `printf 'COVEN_HOME=%s\\nMANIFEST=%s\\nDIRS=%s\\nBYPASS=%s\\n' "$COVEN_HOME" "\${COVEN_HARNESS_ADAPTER_MANIFEST-}" "\${COVEN_HARNESS_ADAPTER_DIRS-}" "\${COVEN_CLAUDE_BYPASS_PERMISSIONS-}" > ${JSON.stringify(envFile)}`,
          `printf '%s\\n' ${JSON.stringify(summaryLine)}`,
          `exit ${exitCode}`
        ].join('\n')
      );
      chmodSync(fakeCargo, 0o755);

      const result = spawnSync('bash', ['-c', snippet], {
        encoding: 'utf8',
        env: {
          ...process.env,
          PATH: `${binDir}:${process.env.PATH ?? ''}`,
          COVEN_HARNESS_ADAPTER_MANIFEST: 'stale-manifest',
          COVEN_HARNESS_ADAPTER_DIRS: 'stale-dirs',
          COVEN_CLAUDE_BYPASS_PERMISSIONS: '1'
        },
        timeout: 15_000
      });
      assert.ifError(result.error);
      return {
        result,
        args: readFileSync(argsFile, 'utf8').trim().split('\n'),
        envDump: readFileSync(envFile, 'utf8')
      };
    };

    const ok = runWithFakeCargo('test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;');
    assert.equal(ok.result.status, 0, ok.result.stderr);
    assert.deepEqual(ok.args, [
      'test',
      '--locked',
      '-p',
      'coven-cli',
      '--lib',
      'installed_claude_scoped',
      '--',
      '--ignored',
      '--nocapture'
    ]);
    assert.match(ok.envDump, /^COVEN_HOME=.+$/m);
    assert.match(ok.envDump, /^MANIFEST=$/m);
    assert.match(ok.envDump, /^DIRS=$/m);
    assert.match(ok.envDump, /^BYPASS=$/m);

    for (const badSummary of [
      'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;',
      'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;',
      'test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;',
      'test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out;'
    ]) {
      const rejected = runWithFakeCargo(badSummary, 0);
      assert.equal(rejected.result.status, 1, `expected rejection for: ${badSummary}`);
      assert.match(rejected.result.stderr, /Expected two passing installed Claude tests/);
    }

    const cargoFailure = runWithFakeCargo(
      'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;',
      101
    );
    assert.equal(cargoFailure.result.status, 101, 'pipefail must preserve cargo exit status 101');
  }
);

test('native-workspace frame measurement selects library tests while keeping the binary build', () => {
  const docPath = 'docs/development/native-workspace.md';
  const contract = QUALIFICATION_SELECTOR_CONTRACTS.find((entry) => entry.path === docPath);
  assert.ok(contract, `missing qualification contract for ${docPath}`);
  assert.deepEqual(validateQualificationDoc(docPath, readRepoFile(docPath), contract), []);
});

test('coven-mobile-apple README compatibility check selects coven-cli library tests', () => {
  const docPath = 'crates/coven-mobile-apple/README.md';
  const contract = QUALIFICATION_SELECTOR_CONTRACTS.find((entry) => entry.path === docPath);
  assert.ok(contract, `missing qualification contract for ${docPath}`);
  assert.deepEqual(validateQualificationDoc(docPath, readRepoFile(docPath), contract), []);
});

test('mobile memory recovery doc selects coven-cli library tests', () => {
  const docPath = 'crates/coven-cli/src/mobile_memory/RECOVERY.md';
  const contract = QUALIFICATION_SELECTOR_CONTRACTS.find((entry) => entry.path === docPath);
  assert.ok(contract, `missing qualification contract for ${docPath}`);
  assert.deepEqual(validateQualificationDoc(docPath, readRepoFile(docPath), contract), []);
});

test('trusted-device introduction doc selects coven-cli library tests for policy and introduction', () => {
  const docPath = 'crates/coven-cli/src/mobile_memory/TRUSTED-DEVICE-INTRODUCTION.md';
  const contract = QUALIFICATION_SELECTOR_CONTRACTS.find((entry) => entry.path === docPath);
  assert.ok(contract, `missing qualification contract for ${docPath}`);
  assert.deepEqual(validateQualificationDoc(docPath, readRepoFile(docPath), contract), []);
});
