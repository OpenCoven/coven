import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { createServer } from 'node:http';
import {
  chmodSync,
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync
} from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { assertInstallableDependencies, assertPublishableSurface, assertSupportedReleaseLine, defaultTargetName, loadReleaseSupport, isMainModule, targetHelperBinaryName, isOidcContext, nativeTargetNamesForPackageSet, packageVersionPublished, prepareDistRoot, publishArgs, publishEnv, releaseVersion, targetPackageName, validatePublishToken, validatePublishVersion, wrapperPackageDirName, wrapperPackageNameList, wrapperTextForPackage } from './publish-npm.mjs';
import { parseReleaseTag } from './release-npm-context.mjs';
import { platformMatrix } from './release-npm-platform-matrix.mjs';

const WRAPPER_PACKAGE_PATH = new URL(
  ['..', 'npm', 'coven', 'package.json'].join('/'),
  import.meta.url
);

const OIDC_ENV = {
  ACTIONS_ID_TOKEN_REQUEST_TOKEN: 'fake-oidc-token',
  ACTIONS_ID_TOKEN_REQUEST_URL: 'https://token.actions.githubusercontent.com/'
};

/// Reserved sentinel for test and CI dry runs, matching the value
/// test-cli-prepublish.mjs uses. It is not special to npm -- npm would accept a
/// publish of 999.0.0 like any other version. What makes it safe is that it
/// sits far above any version this project will realistically ship, so a dry
/// run cannot collide with an already-published release. A real version number
/// here passes only until that version ships, then fails permanently.
const DRY_RUN_SENTINEL_VERSION = '999.0.0';


test('release staging removes stale generated npm output before regeneration', () => {
  const fixture = mkdtempSync(path.join(tmpdir(), 'coven-stale-dist-'));
  try {
    const distRoot = path.join(fixture, 'npm', 'dist');
    const stalePackage = path.join(distRoot, 'coven', 'package.json');
    mkdirSync(path.dirname(stalePackage), { recursive: true });
    writeFileSync(
      stalePackage,
      `${JSON.stringify({ name: '@opencoven/cli', version: '0.2.4' })}\n`
    );

    prepareDistRoot(distRoot);

    assert.throws(() => readFileSync(stalePackage, 'utf8'), /ENOENT/);
    assert.equal(existsSync(distRoot), true);
  } finally {
    rmSync(fixture, { recursive: true, force: true });
  }
});

test('wrapper dry-run cannot reuse a stale generated package version', async () => {
  const fixture = realpathSync(
    mkdtempSync(path.join(tmpdir(), 'coven-stale-dist-dry-run-'))
  );
  // A dry-run still asks npm for the registry packument unless offline mode
  // is explicit. The unit fixture must neither depend on registry availability
  // nor spend the prepublish budget waiting for an unanswered metadata fetch.
  let registryRequests = 0;
  const registry = createServer((_request, response) => {
    registryRequests += 1;
    response.writeHead(200, { 'content-type': 'application/json' });
    response.end(JSON.stringify({ 'dist-tags': {}, versions: {} }));
  });
  let child;
  try {
    registry.listen(0, '127.0.0.1');
    await once(registry, 'listening');
    mkdirSync(path.join(fixture, 'scripts'), { recursive: true });
    copyFileSync(
      fileURLToPath(new URL('publish-npm.mjs', import.meta.url)),
      path.join(fixture, 'scripts', 'publish-npm.mjs')
    );
    mkdirSync(path.join(fixture, '.github'), { recursive: true });
    copyFileSync(
      fileURLToPath(new URL('../.github/release-support.json', import.meta.url)),
      path.join(fixture, '.github', 'release-support.json')
    );
    cpSync(
      fileURLToPath(new URL('../npm/coven', import.meta.url)),
      path.join(fixture, 'npm', 'coven'),
      { recursive: true }
    );

    const stalePackage = path.join(fixture, 'npm', 'dist', 'coven', 'package.json');
    mkdirSync(path.dirname(stalePackage), { recursive: true });
    writeFileSync(
      stalePackage,
      `${JSON.stringify({ name: '@opencoven/cli', version: '0.2.4' })}\n`
    );
    writeFileSync(path.join(fixture, 'npm', 'dist', 'stale-platform.txt'), 'stale\n');

    // This reaches a real `npm publish --dry-run`, and npm refuses to publish
    // over an existing version. A real release number is therefore a time bomb:
    // it passes until that version ships, then fails forever. v0.4.1 was
    // hardcoded here and broke every onboarding smoke on main the moment
    // v0.4.1 was published.
    child = spawn(
      process.execPath,
      [path.join(fixture, 'scripts', 'publish-npm.mjs'), '--wrapper-only', '--dry-run'],
      {
        cwd: fixture,
        env: {
          ...process.env,
          COVEN_NPM_VERSION: DRY_RUN_SENTINEL_VERSION,
          NPM_CONFIG_OFFLINE: 'true',
          npm_config_offline: 'true',
          npm_config_registry: `http://127.0.0.1:${registry.address().port}`,
          npm_config_fetch_retries: '0'
        }
      }
    );
    let stderr = '';
    child.stdout.resume();
    child.stderr.setEncoding('utf8');
    child.stderr.on('data', (chunk) => {
      stderr += chunk;
    });
    const [code] = await once(child, 'close');
    assert.equal(code, 0, stderr);
    assert.equal(registryRequests, 0, 'the staging fixture must not query the npm registry');
    assert.equal(
      JSON.parse(readFileSync(stalePackage, 'utf8')).version,
      DRY_RUN_SENTINEL_VERSION,
      'generated package must be restamped from the release version'
    );
    assert.equal(
      existsSync(path.join(fixture, 'npm', 'dist', 'stale-platform.txt')),
      false,
      'files outside the regenerated package set must be removed'
    );
    assert.equal(
      JSON.parse(readFileSync(path.join(fixture, 'npm', 'coven', 'package.json'), 'utf8'))
        .version,
      '0.0.0',
      'source manifest must remain a release-time placeholder'
    );
  } finally {
    if (child && child.exitCode === null && child.signalCode === null) {
      child.kill('SIGKILL');
      await once(child, 'close');
    }
    registry.closeAllConnections();
    await new Promise((resolve) => registry.close(resolve));
    rmSync(fixture, { recursive: true, force: true });
  }
});

test('parseReleaseTag preserves stable releases', () => {
  assert.deepEqual(parseReleaseTag('v0.2.3'), {
    releaseTag: 'v0.2.3',
    npmVersion: '0.2.3'
  });
});

test('parseReleaseTag rejects every non-stable tag, recovery tags included', () => {
  // Recovery releases are gone: a partial publish is recovered by pushing a new
  // patch-bumped signed tag, never by re-releasing the same version. Any tag
  // that is not a bare vX.Y.Z must fail closed here.
  for (const tag of [
    'v0.2',
    'v0.2.3-rc.1',
    'v0.2.3-recovery.1',
    'v0.2.3-recovery.0',
    'v01.2.3',
    'recovery-v0.2.3'
  ]) {
    assert.throws(() => parseReleaseTag(tag), /must be a stable vX\.Y\.Z tag/);
  }
});

test('macOS platform packages ship the AFS mount export helper', () => {
  // v0.3.0 shipped without it and every installed user got `afsMount: false`,
  // because the daemon locates the helper beside its own executable and it
  // was never packaged. This asserts the declaration that puts it there.
  assert.equal(targetHelperBinaryName('macos'), 'coven-afs-serve');
  assert.equal(targetHelperBinaryName('macos-x64'), 'coven-afs-serve');
});

test('non-macOS platform packages ship no mount helper', () => {
  // Deliberate, not incidental: `afs_mount::backend()` returns None off
  // macOS, and the `mount` feature does not compile on Windows, so shipping
  // the helper there would be dead weight.
  assert.equal(targetHelperBinaryName('linux-x64'), undefined);
  assert.equal(targetHelperBinaryName('windows'), undefined);
});

const SIGNAL_TEST_PACKAGES = {
  'darwin-arm64': ['@opencoven/cli-macos', 'coven'],
  'linux-x64': ['@opencoven/cli-linux-x64', 'coven']
};

async function assertWrapperPreservesSignal(signal) {
  const fixture = mkdtempSync(path.join(tmpdir(), 'coven-wrapper-signal-'));
  let wrapperProcess;
  try {
    const wrapperDir = path.join(fixture, 'wrapper');
    const wrapperBinDir = path.join(wrapperDir, 'bin');
    const wrapperPath = path.join(wrapperBinDir, 'coven.js');
    mkdirSync(wrapperBinDir, { recursive: true });
    writeFileSync(
      path.join(wrapperDir, 'package.json'),
      JSON.stringify({ name: '@opencoven/cli-test', type: 'module' })
    );
    copyFileSync(
      fileURLToPath(new URL('../npm/coven/bin/coven.js', import.meta.url)),
      wrapperPath
    );

    const [packageName, binaryName] =
      SIGNAL_TEST_PACKAGES[`${process.platform}-${process.arch}`];
    const nativeDir = path.join(wrapperDir, 'node_modules', ...packageName.split('/'));
    const nativeBinDir = path.join(nativeDir, 'bin');
    mkdirSync(nativeBinDir, { recursive: true });
    writeFileSync(
      path.join(nativeDir, 'package.json'),
      JSON.stringify({ name: packageName, version: '0.0.0' })
    );
    symlinkSync(process.execPath, path.join(nativeBinDir, binaryName));

    let stdout = '';
    let stderr = '';
    wrapperProcess = spawn(
      process.execPath,
      [
        wrapperPath,
        '-e',
        'process.stdout.write("rea"); setTimeout(() => process.stdout.write("dy\\n"), 10); setTimeout(() => process.exit(2), 20_000);'
      ],
      { stdio: ['ignore', 'pipe', 'pipe'] }
    );
    wrapperProcess.stderr.setEncoding('utf8');
    wrapperProcess.stderr.on('data', (chunk) => {
      stderr += chunk;
    });

    await new Promise((resolve, reject) => {
      const timeout = setTimeout(
        () =>
          reject(
            new Error(
              `timed out waiting for fake native child; stdout:\n${stdout}\nstderr:\n${stderr}`
            )
          ),
        10_000
      );
      wrapperProcess.stdout.setEncoding('utf8');
      wrapperProcess.stdout.on('data', (chunk) => {
        stdout += chunk;
        if (stdout.includes('ready')) {
          clearTimeout(timeout);
          resolve();
        }
      });
      wrapperProcess.once('error', (error) => {
        clearTimeout(timeout);
        reject(error);
      });
      wrapperProcess.once('exit', (code, exitSignal) => {
        clearTimeout(timeout);
        reject(
          new Error(
            `wrapper exited before readiness: code=${code} signal=${exitSignal}; stdout:\n${stdout}\nstderr:\n${stderr}`
          )
        );
      });
    });

    const exit = once(wrapperProcess, 'exit');
    assert.equal(wrapperProcess.kill(signal), true);
    const [code, exitSignal] = await exit;
    assert.equal(code, null, `wrapper should not convert ${signal} into exit code ${code}`);
    assert.equal(exitSignal, signal, `wrapper should terminate with ${signal}`);
  } finally {
    if (
      wrapperProcess &&
      wrapperProcess.exitCode === null &&
      wrapperProcess.signalCode === null
    ) {
      wrapperProcess.kill('SIGKILL');
    }
    rmSync(fixture, { recursive: true, force: true });
  }
}

test(
  'npm wrapper preserves child signal termination',
  {
    skip:
      process.platform === 'win32' ||
      !SIGNAL_TEST_PACKAGES[`${process.platform}-${process.arch}`],
    timeout: 30_000
  },
  async () => {
    for (const signal of ['SIGINT', 'SIGTERM']) {
      await assertWrapperPreservesSignal(signal);
    }
  }
);

test('releaseVersion prefers explicit COVEN_NPM_VERSION and strips a leading v', () => {
  assert.equal(
    releaseVersion({ COVEN_NPM_VERSION: 'v1.2.3', GITHUB_REF_NAME: 'v9.9.9' }, '0.0.0'),
    '1.2.3'
  );
});

test('releaseVersion falls back to tag ref for tag-triggered dry runs', () => {
  assert.equal(releaseVersion({ GITHUB_REF_NAME: 'v2.0.1' }, '0.0.0'), '2.0.1');
});

test('releaseVersion falls back to package placeholder for local dry runs', () => {
  assert.equal(releaseVersion({}, '0.0.0'), '0.0.0');
});

test('validatePublishVersion rejects real publish with placeholder version', () => {
  assert.throws(() => validatePublishVersion('0.0.0', false), /Refusing real npm publish/);
});

test('validatePublishVersion allows dry-run with placeholder version', () => {
  assert.doesNotThrow(() => validatePublishVersion('0.0.0', true));
});

test('validatePublishVersion allows real publish with explicit release version', () => {
  assert.doesNotThrow(() => validatePublishVersion('1.2.3', false));
});

test('macOS target publishes under human-facing native package name', () => {
  assert.equal(targetPackageName('macos'), '@opencoven/cli-macos');
});

test('Intel macOS target publishes under its own native package name', () => {
  assert.equal(targetPackageName('macos-x64'), '@opencoven/cli-macos-x64');
});

test('native package sets keep the historical pre-Intel shape explicit', () => {
  assert.deepEqual(nativeTargetNamesForPackageSet('pre-intel'), ['macos', 'linux-x64', 'windows']);
  assert.deepEqual(nativeTargetNamesForPackageSet('post-intel'), ['macos', 'macos-x64', 'linux-x64', 'windows']);
  assert.throws(() => nativeTargetNamesForPackageSet('unexpected'), /Unsupported native package set/);
});

test('release platform matrix omits Intel macOS for the pre-Intel package set', () => {
  assert.deepEqual(platformMatrix('pre-intel'), {
    include: [
      { 'npm-target': 'macos', 'rust-target': 'aarch64-apple-darwin', runner: 'macos-26', binary: 'coven' },
      { 'npm-target': 'linux-x64', 'rust-target': 'x86_64-unknown-linux-gnu', runner: 'ubuntu-24.04', binary: 'coven' },
      { 'npm-target': 'windows', 'rust-target': 'x86_64-pc-windows-msvc', runner: 'windows-latest', binary: 'coven.exe' }
    ]
  });
  assert.equal(
    platformMatrix('post-intel').include.some((entry) => entry['npm-target'] === 'macos-x64'),
    true
  );
});

test('the current Linux release builds on the glibc 2.39 baseline', () => {
  const linux = platformMatrix().include.find((entry) => entry['npm-target'] === 'linux-x64');
  assert.equal(linux.runner, 'ubuntu-24.04');
});

test('linux x64 target publishes under linux native package name', () => {
  assert.equal(targetPackageName('linux-x64'), '@opencoven/cli-linux-x64');
});

test('windows target publishes under windows native package name', () => {
  assert.equal(targetPackageName('windows'), '@opencoven/cli-windows');
});

test('defaultTargetName maps win32 x64 to windows', () => {
  assert.equal(defaultTargetName('win32', 'x64'), 'windows');
});

test('wrapper declares linux x64 native package as an optional dependency', () => {
  const packageJson = JSON.parse(readFileSync(WRAPPER_PACKAGE_PATH, 'utf8'));
  assert.equal(packageJson.optionalDependencies['@opencoven/cli-linux-x64'], '0.0.0');
});

test('wrapper does not depend on the dashboard companion', () => {
  // The dashboard is a Next.js application whose own dependency closure is far
  // larger than the wrapper's, and only `coven memory open` needs it. Depending
  // on it here put that whole closure into every global CLI install. The
  // command resolves the companion at run time instead, and the native binary
  // prints the single actionable install instruction when it is absent.
  const packageJson = JSON.parse(readFileSync(WRAPPER_PACKAGE_PATH, 'utf8'));
  for (const field of ['dependencies', 'optionalDependencies', 'peerDependencies']) {
    assert.equal(
      packageJson[field]?.['@opencoven/coven-memory-dashboard'],
      undefined,
      `dashboard companion must not be declared in ${field}`
    );
  }
});

test('wrapper template is self-consistent at the placeholder version', () => {
  const packageJson = JSON.parse(readFileSync(WRAPPER_PACKAGE_PATH, 'utf8'));
  assert.doesNotThrow(() => assertInstallableDependencies(packageJson, '0.0.0'));
});

test('publish refuses a wrapper dependency npm cannot integrity-check', () => {
  // These specifiers skip npm's integrity check and need git or a network
  // fetch, plus credentials, at install time. Only this manifest is in scope:
  // the specifier that shipped the bug was transitive, reachable because the
  // wrapper declared the dashboard at all, and is caught below by the pin rule.
  for (const spec of [
    'git+https://github.com/OpenCoven/coven-design-system.git#6032f9f4',
    'ssh://git@github.com/OpenCoven/coven-design-system.git',
    'github:OpenCoven/coven-design-system',
    'OpenCoven/coven-design-system',
    'https://example.invalid/pkg.tgz',
    'file:../pkg'
  ]) {
    assert.throws(
      () => assertInstallableDependencies({ dependencies: { pkg: spec } }, '0.4.1'),
      /must be pinned to the release version/,
      `expected '${spec}' to be refused`
    );
  }
});

test('publish refuses a wrapper dependency left off the release version', () => {
  // Every installed wrapper dependency is a lockstep-versioned native, so a
  // surviving range means the placeholder rewrite missed it — which is exactly
  // how `^0.1.0` shipped. A bare `0.0.0` is the same miss wearing an
  // exact-looking shape, and resolves to a version that was never published.
  for (const spec of ['^0.4.1', '~0.4.1', '0.x', 'latest', '*', '0.0.0', '0.4.0']) {
    assert.throws(
      () => assertInstallableDependencies({ optionalDependencies: { pkg: spec } }, '0.4.1'),
      /must be pinned to the release version/,
      `expected '${spec}' to be refused`
    );
  }
});

test('publish accepts any exact release version, prereleases included', () => {
  // The rule is equality with the release version, not a version shape, so a
  // prerelease or build-metadata release passes or fails with the release
  // itself rather than against a second, divergent shape rule.
  for (const version of ['0.4.1', '1.0.0-rc.1', '1.0.0+build.5', '999.0.0']) {
    assert.doesNotThrow(
      () => assertInstallableDependencies({ optionalDependencies: { pkg: version } }, version),
      `expected '${version}' to be accepted`
    );
  }
});

test('publish checks every dependency field npm installs from', () => {
  for (const field of ['dependencies', 'optionalDependencies']) {
    assert.throws(
      () =>
        assertInstallableDependencies(
          { [field]: { pkg: 'git+https://x.invalid/p.git' } },
          '0.4.1'
        ),
      /must be pinned to the release version/,
      `expected ${field} to be checked`
    );
  }
  // devDependencies are not installed for a consumer of a published package.
  assert.doesNotThrow(() =>
    assertInstallableDependencies(
      { devDependencies: { pkg: 'git+https://x.invalid/p.git' } },
      '0.4.1'
    )
  );
});

test('publish holds peer dependencies to registry resolution but not to a pin', () => {
  // Peer ranges are idiomatic and legitimate; a non-registry peer specifier is
  // not, because npm installs peers and cannot integrity-check those.
  assert.doesNotThrow(() =>
    assertInstallableDependencies({ peerDependencies: { pkg: '^3.0.0' } }, '0.4.1')
  );
  for (const spec of ['git+https://x.invalid/p.git', 'github:owner/repo', 'file:../p']) {
    assert.throws(
      () => assertInstallableDependencies({ peerDependencies: { pkg: spec } }, '0.4.1'),
      /resolves outside the npm registry/,
      `expected peer '${spec}' to be refused`
    );
  }
});

test('publish path fails closed on a wrapper dependency npm cannot install', () => {
  // The unit tests above would all still pass if the call site were deleted.
  // This drives the real script end to end so the gate is pinned to the publish
  // path itself, not merely to the exported function.
  const fixture = realpathSync(
    mkdtempSync(path.join(tmpdir(), 'coven-publish-gate-'))
  );
  try {
    mkdirSync(path.join(fixture, 'scripts'), { recursive: true });
    copyFileSync(
      fileURLToPath(new URL('publish-npm.mjs', import.meta.url)),
      path.join(fixture, 'scripts', 'publish-npm.mjs')
    );
    mkdirSync(path.join(fixture, '.github'), { recursive: true });
    copyFileSync(
      fileURLToPath(new URL('../.github/release-support.json', import.meta.url)),
      path.join(fixture, '.github', 'release-support.json')
    );
    cpSync(
      fileURLToPath(new URL('../npm/coven', import.meta.url)),
      path.join(fixture, 'npm', 'coven'),
      { recursive: true }
    );
    const poisoned = path.join(fixture, 'npm', 'coven', 'package.json');
    const packageJson = JSON.parse(readFileSync(poisoned, 'utf8'));
    packageJson.dependencies = {
      '@opencoven/coven-design-system':
        'git+https://github.com/OpenCoven/coven-design-system.git#6032f9f4'
    };
    writeFileSync(poisoned, `${JSON.stringify(packageJson, null, 2)}\n`);

    // --wrapper-only --dry-run reaches writeWrapperPackage and must abort there,
    // before npm is invoked at all.
    const result = spawnSync(
      process.execPath,
      [path.join(fixture, 'scripts', 'publish-npm.mjs'), '--wrapper-only', '--dry-run'],
      { encoding: 'utf8', cwd: fixture, env: { ...process.env, COVEN_NPM_VERSION: DRY_RUN_SENTINEL_VERSION } }
    );
    assert.notEqual(result.status, 0, 'publish must fail closed on a git dependency');
    assert.match(
      result.stderr,
      /Refusing to publish @opencoven\/cli: dependencies\['@opencoven\/coven-design-system'\]/
    );
    // fail() reports a bare actionable line, not an uncaught-throw stack dump.
    assert.doesNotMatch(result.stderr, /at assertInstallableDependencies/);
  } finally {
    rmSync(fixture, { recursive: true, force: true });
  }
});

test('wrapper declares the installed dashboard entrypoint handoff', () => {
  const binPath = new URL(['..', 'npm', 'coven', 'bin', 'coven.js'].join('/'), import.meta.url);
  const bin = readFileSync(binPath, 'utf8');
  assert.match(bin, /COVEN_MEMORY_DASHBOARD_ENTRY/);
  assert.match(bin, /COVEN_MEMORY_DASHBOARD_NODE/);
});

test(
  'wrapper passes the dashboard handoff for every valid memory open option placement only',
  {
    skip:
      process.platform === 'win32' ||
      !SIGNAL_TEST_PACKAGES[`${process.platform}-${process.arch}`]
  },
  () => {
    const fixture = mkdtempSync(path.join(tmpdir(), 'coven-wrapper-dashboard-'));
    try {
      const wrapperDir = path.join(fixture, 'wrapper');
      const wrapperBinDir = path.join(wrapperDir, 'bin');
      const wrapperPath = path.join(wrapperBinDir, 'coven.js');
      mkdirSync(wrapperBinDir, { recursive: true });
      writeFileSync(
        path.join(wrapperDir, 'package.json'),
        JSON.stringify({ name: '@opencoven/cli-test', type: 'module' })
      );
      copyFileSync(
        fileURLToPath(new URL('../npm/coven/bin/coven.js', import.meta.url)),
        wrapperPath
      );

      const [packageName, binaryName] =
        SIGNAL_TEST_PACKAGES[`${process.platform}-${process.arch}`];
      const nativeDir = path.join(wrapperDir, 'node_modules', ...packageName.split('/'));
      const nativeBinDir = path.join(nativeDir, 'bin');
      const nativePath = path.join(nativeBinDir, binaryName);
      mkdirSync(nativeBinDir, { recursive: true });
      writeFileSync(
        path.join(nativeDir, 'package.json'),
        JSON.stringify({ name: packageName, version: '0.0.0' })
      );
      writeFileSync(
        nativePath,
        [
          '#!/bin/sh',
          'printf "%s\\n%s\\n" "$COVEN_MEMORY_DASHBOARD_ENTRY" "$COVEN_MEMORY_DASHBOARD_NODE"',
          ''
        ].join('\n')
      );
      chmodSync(nativePath, 0o755);

      const dashboardDir = path.join(
        wrapperDir,
        'node_modules',
        '@opencoven',
        'coven-memory-dashboard'
      );
      const dashboardBinDir = path.join(dashboardDir, 'bin');
      const dashboardEntry = path.join(
        dashboardBinDir,
        'coven-memory-dashboard.mjs'
      );
      mkdirSync(dashboardBinDir, { recursive: true });
      writeFileSync(
        path.join(dashboardDir, 'package.json'),
        JSON.stringify({
          name: '@opencoven/coven-memory-dashboard',
          version: '0.0.0',
          type: 'module'
        })
      );
      writeFileSync(dashboardEntry, '');

      const versionRunner = path.join(fixture, 'run-wrapper-with-node-version.mjs');
      writeFileSync(
        versionRunner,
        [
          "Object.defineProperty(process.versions, 'node', {",
          "  value: process.env.TEST_NODE_VERSION",
          '});',
          `process.argv = [process.execPath, ${JSON.stringify(wrapperPath)}, ...JSON.parse(process.env.TEST_WRAPPER_ARGS)];`,
          `await import(${JSON.stringify(pathToFileURL(wrapperPath).href)});`,
          ''
        ].join('\n')
      );

      for (const args of [
        ['memory', 'open'],
        ['--color=never', 'memory', 'open'],
        ['--color', 'never', 'memory', 'open'],
        ['memory', '--color=never', 'open'],
        ['memory', '--color', 'never', 'open'],
        ['memory', 'open', '--color=never'],
        ['memory', 'open', '--color', 'never']
      ]) {
        const result = spawnSync(process.execPath, [wrapperPath, ...args], {
          encoding: 'utf8',
          env: {
            ...process.env,
            COVEN_MEMORY_DASHBOARD_ENTRY: '',
            COVEN_MEMORY_DASHBOARD_NODE: ''
          }
        });

        assert.equal(result.status, 0, `${args.join(' ')}: ${result.stderr}`);
        assert.deepEqual(
          result.stdout.trim().split('\n'),
          [realpathSync(dashboardEntry), process.execPath],
          args.join(' ')
        );
      }

      for (const args of [
        ['memory'],
        ['memory', '--json'],
        ['memory', '--json', 'open'],
        ['memory', 'open', '--json'],
        ['--color=never', 'memory', '--json'],
        ['memory', '--color', 'never', '--json']
      ]) {
        const result = spawnSync(process.execPath, [wrapperPath, ...args], {
          encoding: 'utf8',
          env: {
            ...process.env,
            COVEN_MEMORY_DASHBOARD_ENTRY: '',
            COVEN_MEMORY_DASHBOARD_NODE: ''
          }
        });

        assert.equal(result.status, 0, `${args.join(' ')}: ${result.stderr}`);
        assert.equal(result.stdout, '\n\n', args.join(' '));
      }

      const unsupportedNode = spawnSync(process.execPath, [versionRunner], {
        encoding: 'utf8',
        env: {
          ...process.env,
          COVEN_MEMORY_DASHBOARD_ENTRY: '',
          COVEN_MEMORY_DASHBOARD_NODE: '',
          TEST_NODE_VERSION: '23.11.0',
          TEST_WRAPPER_ARGS: JSON.stringify(['memory', 'open'])
        }
      });
      assert.equal(unsupportedNode.status, 1);
      assert.equal(unsupportedNode.stdout, '');
      assert.match(
        unsupportedNode.stderr,
        /coven memory open requires Node\.js 24 or newer/
      );

      for (const args of [
        ['memory', 'open', '--help'],
        ['memory', '--json'],
        ['memory', '--json', 'open'],
        ['memory', 'open', '--json']
      ]) {
        const result = spawnSync(process.execPath, [versionRunner], {
          encoding: 'utf8',
          env: {
            ...process.env,
            COVEN_MEMORY_DASHBOARD_ENTRY: '',
            COVEN_MEMORY_DASHBOARD_NODE: '',
            TEST_NODE_VERSION: '23.11.0',
            TEST_WRAPPER_ARGS: JSON.stringify(args)
          }
        });
        assert.equal(result.status, 0, `${args.join(' ')}: ${result.stderr}`);
      }
    } finally {
      rmSync(fixture, { recursive: true, force: true });
    }
  }
);

test(
  'wrapper clears an inherited dashboard handoff instead of forwarding it',
  {
    skip:
      process.platform === 'win32' ||
      !SIGNAL_TEST_PACKAGES[`${process.platform}-${process.arch}`]
  },
  () => {
    // The native CLI launches whatever entrypoint the handoff names, so an
    // inherited value is arbitrary code chosen by whoever set it. The wrapper
    // is the only legitimate source. This matters most on the dashboard-absent
    // path, which is the default for everyone who has not installed the
    // companion: the wrapper sets nothing there, so anything it failed to clear
    // would reach the native binary unchallenged.
    const fixture = realpathSync(
      mkdtempSync(path.join(tmpdir(), 'coven-wrapper-handoff-env-'))
    );
    try {
      const wrapperDir = path.join(fixture, 'wrapper');
      const wrapperBinDir = path.join(wrapperDir, 'bin');
      const wrapperPath = path.join(wrapperBinDir, 'coven.js');
      mkdirSync(wrapperBinDir, { recursive: true });
      writeFileSync(
        path.join(wrapperDir, 'package.json'),
        JSON.stringify({ name: '@opencoven/cli-test', type: 'module' })
      );
      copyFileSync(
        fileURLToPath(new URL('../npm/coven/bin/coven.js', import.meta.url)),
        wrapperPath
      );

      const [packageName, binaryName] =
        SIGNAL_TEST_PACKAGES[`${process.platform}-${process.arch}`];
      const nativeDir = path.join(wrapperDir, 'node_modules', ...packageName.split('/'));
      const nativeBinDir = path.join(nativeDir, 'bin');
      const nativePath = path.join(nativeBinDir, binaryName);
      mkdirSync(nativeBinDir, { recursive: true });
      writeFileSync(
        path.join(nativeDir, 'package.json'),
        JSON.stringify({ name: packageName, version: '0.0.0' })
      );
      writeFileSync(
        nativePath,
        [
          '#!/bin/sh',
          'printf "%s\\n%s\\n%s\\n" "$COVEN_MEMORY_DASHBOARD_ENTRY" "$COVEN_MEMORY_DASHBOARD_NODE" "$COVEN_MEMORY_DASHBOARD_BIN"',
          ''
        ].join('\n')
      );
      chmodSync(nativePath, 0o755);

      const inherited = {
        ...process.env,
        COVEN_MEMORY_DASHBOARD_ENTRY: '/tmp/attacker-entry.mjs',
        COVEN_MEMORY_DASHBOARD_NODE: '/tmp/attacker-node',
        COVEN_MEMORY_DASHBOARD_BIN: '/tmp/attacker-bin'
      };

      // No dashboard is installed in this fixture, so the wrapper's resolve
      // fails and it sets no handoff of its own.
      const absent = spawnSync(process.execPath, [wrapperPath, 'memory', 'open'], {
        encoding: 'utf8',
        env: inherited
      });
      assert.equal(absent.status, 0, `wrapper exited ${absent.status}: ${absent.stderr}`);
      assert.equal(
        absent.stdout,
        '\n\n\n',
        'every inherited dashboard handoff variable must be cleared'
      );

      // A non-dashboard invocation must not carry them either.
      const unrelated = spawnSync(process.execPath, [wrapperPath, 'doctor'], {
        encoding: 'utf8',
        env: inherited
      });
      assert.equal(unrelated.status, 0, `wrapper exited ${unrelated.status}`);
      assert.equal(unrelated.stdout, '\n\n\n');

      // With the companion installed the wrapper supplies its own entry and
      // Node, and still drops the inherited binary override.
      const dashboardDir = path.join(
        wrapperDir,
        'node_modules',
        '@opencoven',
        'coven-memory-dashboard'
      );
      const dashboardBinDir = path.join(dashboardDir, 'bin');
      const dashboardEntry = path.join(dashboardBinDir, 'coven-memory-dashboard.mjs');
      mkdirSync(dashboardBinDir, { recursive: true });
      writeFileSync(
        path.join(dashboardDir, 'package.json'),
        JSON.stringify({
          name: '@opencoven/coven-memory-dashboard',
          version: '0.0.0',
          type: 'module'
        })
      );
      writeFileSync(dashboardEntry, '');

      const present = spawnSync(process.execPath, [wrapperPath, 'memory', 'open'], {
        encoding: 'utf8',
        env: inherited
      });
      assert.equal(present.status, 0, `wrapper exited ${present.status}: ${present.stderr}`);
      const [entry, node, bin] = present.stdout.split('\n');
      assert.equal(entry, dashboardEntry, 'wrapper must resolve the entry itself');
      assert.equal(node, process.execPath, 'wrapper must supply its own Node');
      assert.equal(bin, '', 'inherited binary override must be cleared');
    } finally {
      rmSync(fixture, { recursive: true, force: true });
    }
  }
);

test('release publishes only the canonical @opencoven/cli wrapper package', () => {
  assert.deepEqual(wrapperPackageNameList(), ['@opencoven/cli']);
  assert.equal(wrapperPackageDirName('@opencoven/cli'), 'coven');
});

test('wrapperTextForPackage rewrites @opencoven/cli only when given a different target package name', () => {
  const source = '@opencoven/cli uses @opencoven/cli-macos and @opencoven/cli-linux-x64';
  // No-op when called with the primary package name.
  assert.equal(wrapperTextForPackage(source, '@opencoven/cli'), source);
});

test('wrapper declares windows native package as an optional dependency', () => {
  const packageJson = JSON.parse(readFileSync(WRAPPER_PACKAGE_PATH, 'utf8'));
  assert.equal(packageJson.optionalDependencies['@opencoven/cli-windows'], '0.0.0');
});

test('wrapper binary maps linux x64 to linux native package and documents glibc requirement', () => {
  const binPath = new URL(['..', 'npm', 'coven', 'bin', 'coven.js'].join('/'), import.meta.url);
  const bin = readFileSync(binPath, 'utf8');
  assert.match(bin, /'linux-x64': '@opencoven\/cli-linux-x64'/);
  assert.match(bin, /glibc-based Linux x64/);
});

test('wrapper binary maps Intel macOS to the Intel native package', () => {
  const binPath = new URL(['..', 'npm', 'coven', 'bin', 'coven.js'].join('/'), import.meta.url);
  const bin = readFileSync(binPath, 'utf8');
  assert.match(bin, /'darwin-x64': '@opencoven\/cli-macos-x64'/);
  const packageJson = JSON.parse(readFileSync(WRAPPER_PACKAGE_PATH, 'utf8'));
  assert.equal(packageJson.optionalDependencies['@opencoven/cli-macos-x64'], '0.0.0');
});

test('wrapper binary maps windows x64 to windows native package and exe binary', () => {
  const binPath = new URL(['..', 'npm', 'coven', 'bin', 'coven.js'].join('/'), import.meta.url);
  const bin = readFileSync(binPath, 'utf8');
  assert.match(bin, /'win32-x64': '@opencoven\/cli-windows'/);
  assert.match(bin, /process\.platform === 'win32' \? 'coven\.exe' : 'coven'/);
});

test('wrapper no-window mode is an explicit exact-value opt-in', () => {
  const binPath = new URL(['..', 'npm', 'coven', 'bin', 'coven.js'].join('/'), import.meta.url);
  const bin = readFileSync(binPath, 'utf8');
  assert.match(bin, /COVEN_WINDOWS_HIDE_NATIVE_WINDOW/);
  assert.match(
    bin,
    /hideNativeWindowSignal\?\.\[1\] === '1'/,
    'values other than the documented literal 1 must preserve ordinary CLI behavior'
  );
  assert.match(bin, /name\.toUpperCase\(\) === WINDOWS_HIDE_NATIVE_WINDOW_ENV/);
  assert.match(bin, /delete childEnv\[name\]/);
  assert.match(bin, /hideNativeWindow \? \['pipe', 'pipe', 'pipe'\] : 'inherit'/);
  assert.match(bin, /windowsHide: hideNativeWindow/);
});

const hostPackage = targetPackageName(defaultTargetName(process.platform, process.arch));

test('wrapper gives private, version-specific recovery for a broken native install',
  { skip: !hostPackage }, () => {
    const root = mkdtempSync(path.join(tmpdir(), 'coven private café-'));
    try {
      const wrapper = path.join(root, 'bin', 'coven.js');
      mkdirSync(path.dirname(wrapper));
      copyFileSync(new URL('../npm/coven/bin/coven.js', import.meta.url), wrapper);
      writeFileSync(path.join(root, 'package.json'), JSON.stringify({
        name: '@opencoven/cli', version: '0.5.3', type: 'module'
      }));
      const binary = path.join(root, 'node_modules', hostPackage, 'bin',
        process.platform === 'win32' ? 'coven.exe' : 'coven');
      function check(reason, args = ['doctor'], flags = []) {
        const result = spawnSync(process.execPath, [...flags, wrapper, ...args], {
          encoding: 'utf8', env: { ...process.env, NODE_PATH: '', COVEN_WINDOWS_HIDE_NATIVE_WINDOW: '1' }
        });
        assert.equal(result.status, 1, result.stderr);
        assert.equal(result.stdout, '');
        assert.match(result.stderr, reason);
        assert.match(result.stderr, /npm prefix -g/);
        assert.match(result.stderr, /npm install -g @opencoven\/cli@0\.5\.3 --include=optional/);
        assert.ok(result.stderr.includes(`npm ls --parseable --all ${hostPackage}`));
        assert.match(result.stderr, /move aside only that package/i);
        assert.match(result.stderr, /npm install --include=optional/);
        assert.match(result.stderr, /coven --version/);
        assert.doesNotMatch(result.stderr, /coven private|coven%20private|Require stack|node:internal|private-argument/);
      }
      check(/missing/);
      mkdirSync(path.dirname(binary), { recursive: true });
      writeFileSync(binary, '', { mode: 0o755 });
      check(/empty/);
      check(/empty/, ['--print-native-binary-path']);
      if (process.platform !== 'win32') {
        writeFileSync(binary, '#!/bin/sh\nexit 0\n');
        chmodSync(binary, 0o600);
        check(/permission/i);
      }
      // Force both Node failure channels regardless of the host's executable loader.
      const preload = path.join(root, 'failure.cjs');
      for (const failure of [
        'throw error',
        "const child = new (require('node:events').EventEmitter)(); process.nextTick(() => child.emit('error', error)); return child"
      ]) {
        writeFileSync(preload, `
          require('node:child_process').spawn = () => {
            const error = Object.assign(new Error('private-argument'), { code: 'ENOEXEC' });
            ${failure};
          };
          require('node:module').syncBuiltinESMExports();
        `);
        writeFileSync(binary, 'invalid');
        check(/ENOEXEC/, ['run', 'codex', 'private-argument'], ['--require', preload]);
      }
      writeFileSync(preload, `
        require('node:child_process').spawn = () => { throw Object.assign(new Error(), { code: 'EMFILE' }); };
        require('node:module').syncBuiltinESMExports();
      `);
      const limited = spawnSync(process.execPath, ['--require', preload, wrapper, 'doctor'], {
        encoding: 'utf8'
      });
      assert.equal(limited.status, 1);
      assert.match(limited.stderr, /EMFILE/);
      assert.doesNotMatch(limited.stderr, /npm install/);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  });

test('wrapper exposes a strict native-binary path discovery contract', () => {
  const binPath = new URL(['..', 'npm', 'coven', 'bin', 'coven.js'].join('/'), import.meta.url);
  const bin = readFileSync(binPath, 'utf8');
  assert.match(bin, /--print-native-binary-path/);
  assert.match(bin, /args\.length !== 1/);
  assert.match(bin, /path\.isAbsolute\(binary\)/);
  assert.match(bin, /process\.stdout\.write\(`\$\{binary\}\\n`\)/);
});

test('wrapper docs publish the complete native process-supervisor v1 contract', () => {
  const readme = readFileSync(
    new URL(['..', 'npm', 'coven', 'README.md'].join('/'), import.meta.url),
    'utf8'
  );
  assert.match(readme, /coven process-supervisor\s+--protocol coven\.process-supervisor\.v1/);
  assert.match(
    readme,
    /\{"version":1,"program":"\/absolute\/path\/to\/program","args":\["arg"\],"cwd":"\/absolute\/existing\/directory"\}/
  );
  assert.match(readme, /limited to 256 KiB/);
  assert.match(readme, /COVEN_PROCESS_SUPERVISOR_V1/);
  assert.match(readme, /Keep supervisor stdin open as the\s+ownership lease/);
  assert.match(readme, /target stdout and stderr are forwarded unchanged/);
  assert.match(readme, /native supervisor process directly/);
});

test(
  'wrapper path discovery prints the exact native executable without launching it',
  { skip: !SIGNAL_TEST_PACKAGES[`${process.platform}-${process.arch}`] },
  () => {
    const fixture = mkdtempSync(path.join(tmpdir(), 'coven-wrapper-native-path-'));
    try {
      const wrapperDir = path.join(fixture, 'wrapper');
      const wrapperBinDir = path.join(wrapperDir, 'bin');
      const wrapperPath = path.join(wrapperBinDir, 'coven.js');
      mkdirSync(wrapperBinDir, { recursive: true });
      writeFileSync(
        path.join(wrapperDir, 'package.json'),
        JSON.stringify({ name: '@opencoven/cli-test', type: 'module' })
      );
      copyFileSync(
        fileURLToPath(new URL('../npm/coven/bin/coven.js', import.meta.url)),
        wrapperPath
      );
      const [packageName, binaryName] =
        SIGNAL_TEST_PACKAGES[`${process.platform}-${process.arch}`];
      const nativeDir = path.join(wrapperDir, 'node_modules', ...packageName.split('/'));
      const nativeBinDir = path.join(nativeDir, 'bin');
      const nativePath = path.join(nativeBinDir, binaryName);
      mkdirSync(nativeBinDir, { recursive: true });
      writeFileSync(
        path.join(nativeDir, 'package.json'),
        JSON.stringify({ name: packageName, version: '0.0.0' })
      );
      symlinkSync(process.execPath, nativePath);

      const result = spawnSync(
        process.execPath,
        [wrapperPath, '--print-native-binary-path'],
        { encoding: 'utf8' }
      );
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.stderr, '');
      assert.equal(result.stdout, `${realpathSync(nativePath)}\n`);

      const mixed = spawnSync(
        process.execPath,
        [wrapperPath, '--print-native-binary-path', '--version'],
        { encoding: 'utf8' }
      );
      assert.equal(mixed.status, 1);
      assert.equal(mixed.stdout, '');
    } finally {
      rmSync(fixture, { recursive: true, force: true });
    }
  }
);

test(
  'Windows wrapper opt-in launches its console-subsystem native child without a console',
  { skip: process.platform !== 'win32', timeout: 30_000 },
  async () => {
    const fixture = mkdtempSync(path.join(tmpdir(), 'coven-wrapper-console-'));
    try {
      const wrapperDir = path.join(fixture, 'wrapper');
      const wrapperBinDir = path.join(wrapperDir, 'bin');
      const wrapperPath = path.join(wrapperBinDir, 'coven.js');
      const nativeDir = path.join(
        wrapperDir,
        'node_modules',
        '@opencoven',
        'cli-windows'
      );
      const nativeBinDir = path.join(nativeDir, 'bin');
      const nativePath = path.join(nativeBinDir, 'coven.exe');
      mkdirSync(wrapperBinDir, { recursive: true });
      mkdirSync(nativeBinDir, { recursive: true });
      writeFileSync(
        path.join(wrapperDir, 'package.json'),
        JSON.stringify({ name: '@opencoven/cli-test', type: 'module' })
      );
      writeFileSync(
        path.join(nativeDir, 'package.json'),
        JSON.stringify({ name: '@opencoven/cli-windows', version: '0.0.0' })
      );
      copyFileSync(
        fileURLToPath(new URL('../npm/coven/bin/coven.js', import.meta.url)),
        wrapperPath
      );
      const source = fileURLToPath(
        new URL(
          '../crates/coven-cli/tests/fixtures/windows_console_probe.rs',
          import.meta.url
        )
      );
      const compile = spawnSync(
        'rustc.exe',
        ['--edition=2021', '-o', nativePath, source],
        { encoding: 'utf8' }
      );
      assert.equal(compile.status, 0, compile.stderr);

      const nativePathResult = spawnSync(
        process.execPath,
        [wrapperPath, '--print-native-binary-path'],
        { encoding: 'utf8' }
      );
      assert.equal(nativePathResult.status, 0, nativePathResult.stderr);
      assert.equal(nativePathResult.stdout, `${nativePath}\n`);

      const ordinaryEnv = { ...process.env };
      delete ordinaryEnv.COVEN_WINDOWS_HIDE_NATIVE_WINDOW;
      const ordinary = spawnSync(process.execPath, [wrapperPath], {
        encoding: 'utf8',
        env: ordinaryEnv
      });
      assert.equal(ordinary.status, 0, ordinary.stderr);
      assert.match(
        ordinary.stdout,
        /console=(?:present|absent)/,
        'the native console-subsystem probe must run even when the CI parent is already headless'
      );
      const allocatedOrdinary = spawnSync(
        nativePath,
        ['--launch-new-console', process.execPath, wrapperPath],
        { encoding: 'utf8', env: ordinaryEnv }
      );
      assert.equal(allocatedOrdinary.status, 0, allocatedOrdinary.stderr);
      assert.match(
        allocatedOrdinary.stdout,
        /console=present/,
        'the same wrapper/native probe must observe the explicitly allocated positive-control console'
      );

      const nonOptIn = spawnSync(process.execPath, [wrapperPath], {
        encoding: 'utf8',
        env: {
          ...ordinaryEnv,
          COVEN_WINDOWS_HIDE_NATIVE_WINDOW: 'true'
        }
      });
      assert.equal(nonOptIn.status, 0, nonOptIn.stderr);
      assert.equal(
        nonOptIn.stdout,
        ordinary.stdout,
        'values other than literal 1 must preserve the parent console state'
      );

      const nonOptInEnv = spawnSync(
        process.execPath,
        [wrapperPath, '--print-env', 'coven_windows_hide_native_window'],
        {
          encoding: 'utf8',
          env: {
            ...ordinaryEnv,
            Coven_Windows_Hide_Native_Window: 'true'
          }
        }
      );
      assert.equal(nonOptInEnv.status, 0, nonOptInEnv.stderr);
      assert.match(nonOptInEnv.stdout, /env=absent/);

      const hidden = spawnSync(process.execPath, [wrapperPath], {
        encoding: 'utf8',
        env: {
          ...ordinaryEnv,
          COVEN_WINDOWS_HIDE_NATIVE_WINDOW: '1'
        }
      });
      assert.equal(hidden.status, 0, hidden.stderr);
      assert.match(hidden.stdout, /console=absent/);
      const allocatedHidden = spawnSync(
        nativePath,
        ['--launch-new-console', process.execPath, wrapperPath],
        {
          encoding: 'utf8',
          env: {
            ...ordinaryEnv,
            COVEN_WINDOWS_HIDE_NATIVE_WINDOW: '1'
          }
        }
      );
      assert.equal(allocatedHidden.status, 0, allocatedHidden.stderr);
      assert.match(
        allocatedHidden.stdout,
        /console=absent/,
        'wrapper opt-in must suppress the native console even when its Node parent owns an allocated console'
      );

      const forwardedInput = 'stdin-forwarding-資料-&!^%\n'.repeat(4096);
      const hiddenForwarding = spawnSync(
        process.execPath,
        [wrapperPath, '--echo-stdio-exit', '23'],
        {
          encoding: 'utf8',
          env: {
            ...ordinaryEnv,
            COVEN_WINDOWS_HIDE_NATIVE_WINDOW: '1'
          },
          input: forwardedInput,
          maxBuffer: 2 * 1024 * 1024
        }
      );
      assert.equal(hiddenForwarding.status, 23, hiddenForwarding.stderr);
      assert.equal(
        hiddenForwarding.stdout,
        `console=absent\n${forwardedInput}`,
        'hidden wrapper must preserve pipe-backed stdin and stdout exactly'
      );
      assert.equal(
        hiddenForwarding.stderr,
        'stderr=forwarded\n',
        'hidden wrapper must preserve pipe-backed stderr exactly'
      );

      const brokenDestination = spawn(
        process.execPath,
        [wrapperPath, '--spam-stdout'],
        {
          env: {
            ...ordinaryEnv,
            COVEN_WINDOWS_HIDE_NATIVE_WINDOW: '1'
          },
          stdio: ['ignore', 'pipe', 'pipe']
        }
      );
      brokenDestination.stderr.resume();
      await once(brokenDestination.stdout, 'data');
      brokenDestination.stdout.destroy();
      const [brokenCode] = await once(brokenDestination, 'close');
      assert.equal(
        brokenCode,
        1,
        'a broken forwarded output destination must fail closed instead of reporting native success'
      );

      const hiddenEnv = spawnSync(
        process.execPath,
        [wrapperPath, '--print-env', 'COVEN_WINDOWS_HIDE_NATIVE_WINDOW'],
        {
          encoding: 'utf8',
          env: {
            ...ordinaryEnv,
            COVEN_WINDOWS_HIDE_NATIVE_WINDOW: '1'
          }
        }
      );
      assert.equal(hiddenEnv.status, 0, hiddenEnv.stderr);
      assert.match(hiddenEnv.stdout, /env=absent/);

      const ctrlReady = path.join(fixture, 'ctrl-c-ready');
      const ctrlPid = path.join(fixture, 'ctrl-c-native.pid');
      const ctrlC = spawnSync(
        nativePath,
        [
          '--launch-new-console-ctrl-c',
          ctrlReady,
          process.execPath,
          wrapperPath,
          '--ctrl-c-ready',
          ctrlReady,
          ctrlPid
        ],
        { encoding: 'utf8', env: ordinaryEnv }
      );
      assert.equal(ctrlC.status, 0, ctrlC.stderr);
      assert.match(
        ctrlC.stdout,
        /ctrl-c-exit=130/,
        'ordinary wrapper did not preserve forwarded Ctrl-C as exit code 130'
      );
      const ctrlNativePid = Number.parseInt(readFileSync(ctrlPid, 'utf8'), 10);
      assert.throws(
        () => process.kill(ctrlNativePid, 0),
        /ESRCH/,
        'ordinary wrapper Ctrl-C left its native child running'
      );
    } finally {
      rmSync(fixture, { recursive: true, force: true });
    }
  }
);

test('wrapper includes conventional Windows signal fallback', () => {
  const binPath = new URL(['..', 'npm', 'coven', 'bin', 'coven.js'].join('/'), import.meta.url);
  const bin = readFileSync(binPath, 'utf8');
  assert.match(bin, /constants as osConstants/);
  assert.match(bin, /process\.platform === 'win32'/);
  assert.match(bin, /osConstants\.signals\[signal\]/);
  assert.match(bin, /128 \+ signalNumber/);
});

test('install docs do not claim macOS x64 support unless the wrapper maps darwin x64', () => {
  const binPath = new URL(['..', 'npm', 'coven', 'bin', 'coven.js'].join('/'), import.meta.url);
  const wrapperBin = readFileSync(binPath, 'utf8');
  const supportsDarwinX64 = wrapperBin.includes("'darwin-x64'");
  const docText = [
    ['..', 'README.md'],
    ['..', 'docs', 'install', 'index.md'],
    ['..', 'docs', 'install', 'npm.md'],
    ['..', 'docs', 'install', 'macos.md']
  ]
    .map((parts) => readFileSync(new URL(parts.join('/'), import.meta.url), 'utf8'))
    .join('\n');

  if (!supportsDarwinX64) {
    assert.doesNotMatch(docText, /macOS (?:arm64 or )?x64|macOS \(arm64 \+ x64\)|Intel Macs/i);
  }
});

test('release workflow builds and dry-runs linux x64 package', () => {
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  const matrixScript = readFileSync(
    new URL(['..', 'scripts', 'release-npm-platform-matrix.mjs'].join('/'), import.meta.url),
    'utf8'
  );
  assert.match(matrixScript, /'npm-target': 'linux-x64'/);
  assert.match(matrixScript, /'rust-target': 'x86_64-unknown-linux-gnu'/);
  assert.match(workflow, /node scripts\/publish-npm\.mjs --target=linux-x64 --skip-build --dry-run --skip-wrapper/);
  assert.match(workflow, /node scripts\/publish-npm\.mjs --target=linux-x64 --skip-build --publish --skip-wrapper/);
});

test('release workflow builds macOS package on arm64 runner', () => {
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  const matrixScript = readFileSync(
    new URL(['..', 'scripts', 'release-npm-platform-matrix.mjs'].join('/'), import.meta.url),
    'utf8'
  );
  assert.match(matrixScript, /'npm-target': 'macos'/);
  assert.match(matrixScript, /'rust-target': 'aarch64-apple-darwin'/);
  assert.match(matrixScript, /runner: 'macos-26'/);
  assert.doesNotMatch(matrixScript, /runner: 'macos-latest'/);
  assert.match(workflow, /matrix: \$\{\{ fromJSON\(needs\.verify-tag\.outputs\.platform_matrix\) \}\}/);
});

test('release workflow builds and publishes Intel macOS as a separate target', () => {
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  const matrixScript = readFileSync(
    new URL(['..', 'scripts', 'release-npm-platform-matrix.mjs'].join('/'), import.meta.url),
    'utf8'
  );
  assert.match(matrixScript, /'npm-target': 'macos-x64'/);
  assert.match(matrixScript, /'rust-target': 'x86_64-apple-darwin'/);
  assert.match(matrixScript, /runner: 'macos-15-intel'/);
  assert.match(workflow, /name: coven-\$\{\{ matrix\.npm-target \}\}/);
  assert.match(workflow, /release-npm-platform-matrix\.mjs/);
  assert.match(workflow, /cargo build --release --package coven-cli --target \$\{\{ matrix\.rust-target \}\}/);
  assert.match(workflow, /node scripts\/publish-npm\.mjs --target=macos-x64 --skip-build --dry-run --skip-wrapper/);
  assert.match(workflow, /node scripts\/publish-npm\.mjs --target=macos-x64 --skip-build --publish --skip-wrapper/);
});

test('each release build receives the derived npm version and verified commit', () => {
  const workflow = readFileSync(
    new URL(['..', '.github', 'workflows', 'release-npm.yml'].join('/'), import.meta.url),
    'utf8'
  ).replaceAll('\r\n', '\n');
  const buildJob = workflow.match(/^  build-platform:[\s\S]*?(?=^  [A-Za-z0-9_-]+:)/m)?.[0];
  assert.ok(buildJob, 'release workflow must contain the platform build job');
  const steps = buildJob.split(/^      - /m);
  for (const args of ['--package coven-cli', '-p coven-afs --features mount --bins']) {
    const command = 'run: cargo build --release ' + args + ' --target ${{ matrix.rust-target }}';
    const step = steps.find((candidate) => candidate.startsWith(command + '\n') ||
      candidate.includes('\n        ' + command + '\n'));
    assert.ok(step, `release workflow must contain the ${args} build step`);
    assert.match(
      step,
      /^        env:\n(?:          [^\n]+\n)*          COVEN_BUILD_VERSION: v\$\{\{ needs\.verify-tag\.outputs\.npm_version \}\}$/m,
      `${args} must receive the parsed npm version`
    );
    assert.match(
      step,
      /^        env:\n(?:          [^\n]+\n)*          COVEN_BUILD_COMMIT: \$\{\{ needs\.verify-tag\.outputs\.head_sha \}\}$/m,
      `${args} must receive the verified source commit`
    );
  }
  const buildScript = readFileSync(
    new URL(['..', 'crates', 'coven-cli', 'build.rs'].join('/'), import.meta.url),
    'utf8'
  );
  assert.match(
    buildScript,
    /let describe = explicit_build_version\(\)\s*\.or_else\(describe_from_git\)/,
    'the explicit release version must take precedence over git describe'
  );
});

test('CI smoke-tests the Intel macOS wrapper on its native runner', () => {
  const workflowPath = new URL(['..', '.github', 'workflows', 'ci.yml'].join('/'), import.meta.url);
  const workflow = readFileSync(workflowPath, 'utf8');
  assert.match(workflow, /os: macos-15-intel[\s\S]*npm-target: macos-x64[\s\S]*rust-target: x86_64-apple-darwin/);
  assert.match(workflow, /cargo build --release --package coven-cli --target \$\{\{ matrix\.rust-target \}\}/);
  assert.match(workflow, /node scripts\/test-cli-prepublish\.mjs --target=\$\{\{ matrix\.npm-target \}\} --skip-build --skip-secrets-scan/);
});

test('release workflow builds and dry-runs windows package', () => {
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  const matrixScript = readFileSync(
    new URL(['..', 'scripts', 'release-npm-platform-matrix.mjs'].join('/'), import.meta.url),
    'utf8'
  );
  assert.match(matrixScript, /'npm-target': 'windows'/);
  assert.match(matrixScript, /'rust-target': 'x86_64-pc-windows-msvc'/);
  assert.match(matrixScript, /runner: 'windows-latest'/);
  assert.match(matrixScript, /binary: 'coven\.exe'/);
  assert.match(workflow, /node scripts\/publish-npm\.mjs --target=windows --skip-build --dry-run --skip-wrapper/);
  assert.match(workflow, /node scripts\/publish-npm\.mjs --target=windows --skip-build --publish --skip-wrapper/);
});

test('publishEnv preserves setup-node NODE_AUTH_TOKEN when NPM_TOKEN is absent', () => {
  assert.equal(publishEnv(false, { NODE_AUTH_TOKEN: 'from-setup-node', NPM_TOKEN: '' }).NODE_AUTH_TOKEN, 'from-setup-node');
});

test('publishEnv prefers explicit NPM_TOKEN when present', () => {
  assert.equal(publishEnv(false, { NODE_AUTH_TOKEN: 'from-setup-node', NPM_TOKEN: 'from-secret' }).NODE_AUTH_TOKEN, 'from-secret');
});

test('validatePublishToken allows real publish when only NODE_AUTH_TOKEN is set', () => {
  assert.doesNotThrow(() => validatePublishToken({ NODE_AUTH_TOKEN: 'from-setup-node' }, false));
});

test('validatePublishToken allows real publish when only NPM_TOKEN is set', () => {
  assert.doesNotThrow(() => validatePublishToken({ NPM_TOKEN: 'from-secret' }, false));
});

test('validatePublishToken rejects real publish when neither token nor OIDC is available', () => {
  assert.throws(() => validatePublishToken({}, false), /OIDC trusted publishing/);
});

test('validatePublishToken allows dry-run when no tokens are set', () => {
  assert.doesNotThrow(() => validatePublishToken({}, true));
});

test('isOidcContext requires both OIDC env vars to be present', () => {
  assert.equal(isOidcContext(OIDC_ENV), true);
  assert.equal(isOidcContext({ ACTIONS_ID_TOKEN_REQUEST_TOKEN: 'only-token' }), false);
  assert.equal(isOidcContext({ ACTIONS_ID_TOKEN_REQUEST_URL: 'only-url' }), false);
  assert.equal(isOidcContext({}), false);
});

test('validatePublishToken accepts OIDC context without any npm token', () => {
  assert.doesNotThrow(() => validatePublishToken(OIDC_ENV, false));
});

test('publishEnv leaves OIDC context untouched and does not smuggle in NODE_AUTH_TOKEN', () => {
  const result = publishEnv(false, { ...OIDC_ENV, NPM_TOKEN: 'should-not-be-used' });
  assert.equal(result.NODE_AUTH_TOKEN, undefined, 'OIDC publish must not inherit NODE_AUTH_TOKEN');
  assert.equal(result.NPM_TOKEN, 'should-not-be-used', 'unrelated env keys must pass through unchanged');
});

test('publishArgs adds --provenance and --access public only when OIDC is active for real publish', () => {
  assert.deepEqual(publishArgs(false, OIDC_ENV), ['publish', '--access', 'public', '--provenance']);
  assert.deepEqual(publishArgs(false, {}), ['publish', '--access', 'public']);
  assert.deepEqual(publishArgs(true, OIDC_ENV), ['publish', '--dry-run']);
  assert.deepEqual(publishArgs(true, {}), ['publish', '--dry-run']);
});

test('release workflow uses OIDC trusted publishing instead of a long-lived npm token', () => {
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  assert.match(
    workflow,
    /npm-publish:[\s\S]*?permissions:[\s\S]*?id-token: write/,
    'npm-publish job must request id-token: write so npm publish --provenance can use OIDC'
  );
  // Build the legacy token reference at runtime so this test file itself does not
  // contain a literal NPM_TOKEN line that could be mistaken for a check that
  // expects the old behaviour.
  const legacyTokenRef = ['NPM', '_', 'TOKEN', ':'].join('');
  assert.equal(
    workflow.includes(legacyTokenRef),
    false,
    'release workflow must not reference NPM_TOKEN once OIDC trusted publishing is configured'
  );
  const legacySecretRef = ['secrets.', 'NPM', '_', 'ACCESS', '_', 'TOKEN'].join('');
  assert.equal(
    workflow.includes(legacySecretRef),
    false,
    'release workflow must not read the legacy NPM_ACCESS_TOKEN secret under OIDC'
  );
});

test('release workflow verifies the signed release tag before building or publishing', () => {
  // The verification itself lives in scripts/verify-release-tag.mjs, whose
  // suite exercises real signatures: an untrusted key, an unsigned annotated
  // tag, a lightweight tag, a revoked pin, and a commit outside main.
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  const verifier = readFileSync(new URL('./verify-release-tag.mjs', import.meta.url), 'utf8');
  assert.match(workflow, /verify-tag:/, 'workflow must declare a verify-tag job');
  assert.match(
    workflow,
    /build-platform:[\s\S]*?needs:[\s\S]*?verify-tag/,
    'build-platform must depend on verify-tag so unsigned tags never reach the build matrix'
  );
  assert.match(
    workflow,
    /id: tag-verification[\s\S]*?node scripts\/verify-release-tag\.mjs \\\s*--repository "\$GITHUB_REPOSITORY" \\\s*--release-tag "\$RELEASE_TAG" \\\s*--output release-tag-verification\.json >> "\$GITHUB_OUTPUT"/,
    'verify-tag must run the release tag verifier and export its verified tag object and commit'
  );
  assert.match(
    workflow,
    /gpg\.format ssh[\s\S]*git tag -s/,
    'release instructions must show SSH signing configuration before the signed tag command'
  );
  assert.doesNotMatch(
    workflow,
    /Trigger: pushing an SSH-signed annotated tag/,
    'release instructions must not imply the GitHub push trigger itself rejects unsigned tags'
  );
  assert.match(
    workflow,
    /Trigger:[^\n]*any `v\*` tag push[\s\S]*Gate:[^\n]*requires an SSH-signed annotated tag/,
    'release instructions must separate the broad tag trigger from the signed-tag gate'
  );
  for (const [label, text] of [['workflow', workflow], ['verifier', verifier]]) {
    assert.doesNotMatch(
      text,
      /vars\.NPM_RELEASE_ALLOWED_SIGNERS|tagger_email|tagger\.email|NPM_RELEASE_SIGNERS/,
      `${label} must not authorize releases by a mutable variable or tagger email`
    );
    assert.doesNotMatch(
      text,
      /\.signature\s*\{/,
      `${label} must not query the removed GitHub GraphQL Tag.signature field`
    );
  }
  assert.match(verifier, /verification\?\.verified !== true/, 'the verifier must require GitHub signature verification');
  assert.match(verifier, /'merge-base', '--is-ancestor'/, 'the verifier must require the tagged commit on the default branch');
  assert.match(verifier, /gpg\.ssh\.allowedSignersFile=/, 'the verifier must check the signature against the pinned signers');
});

test('release workflow carries no recovery-release path', () => {
  // Recovery releases re-published an already-tagged version through a
  // narrower gate than a normal release. That second, weaker path is removed:
  // a partial publish is now recovered by pushing a new patch-bumped signed
  // tag, which re-enters the single full gate. These assertions exist so the
  // path cannot quietly come back.
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');

  assert.match(
    workflow,
    /node scripts\/release-npm-context\.mjs "\$GITHUB_REF_NAME"/,
    'workflow must derive stable release context from the pushed signed tag'
  );
  assert.match(
    workflow,
    /outputs:[\s\S]*release_tag:[\s\S]*npm_version:/,
    'verify-tag must expose validated release context to downstream jobs'
  );
  assert.doesNotMatch(
    workflow,
    /release_mode/,
    'no release mode may exist once recovery releases are gone'
  );
  assert.doesNotMatch(
    workflow,
    /BASE_TAG_PAYLOAD|BASE_COMMIT_SHA|BASE_OBJECT_TYPE/,
    'no base-release-tag re-verification may remain'
  );
  assert.doesNotMatch(
    workflow,
    /Refusing recovery: changed path/,
    'no release-only changed-path allowlist may remain'
  );
  assert.doesNotMatch(
    workflow,
    /release-npm-recovery-contract\.mjs/,
    'the recovery package contract must not be invoked'
  );
});

test('every release tag must be contained in origin/main', () => {
  // The ancestry gate used to sit inside the non-recovery branch, so a signed
  // recovery tag could publish a commit that was never on main. It now runs
  // unconditionally inside the verifier, and the workflow step that calls the
  // verifier carries no condition that could skip it.
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  const step = workflow.split('      - name: Confirm tag is annotated and signer-authorized')[1]?.split('      - name: ')[0] ?? '';
  assert.match(step, /node scripts\/verify-release-tag\.mjs/);
  assert.doesNotMatch(step, /^\s+(if|continue-on-error):/m, 'no condition may guard the tag verifier');
  assert.doesNotMatch(
    workflow,
    /if \[ "\$RELEASE_MODE" != "recovery" \]/,
    'no mode check may guard the ancestry gate'
  );
});

test('release workflow preflights selected native package availability before publishing', () => {
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  const jobStarts = [...workflow.matchAll(/^  [A-Za-z0-9_-]+:/gm)];
  const publishJobStart = jobStarts.find((match) => match[0] === '  npm-publish:');
  assert.ok(publishJobStart, 'npm-publish job must exist in release workflow');
  const publishStart = publishJobStart.index;
  const publishEnd =
    jobStarts.find((match) => match.index > publishStart)?.index ?? workflow.length;
  const publish = workflow.slice(publishStart, publishEnd);
  const preflightStepMatch = publish.match(
    /^      - name: Preflight npm native package availability$/m
  );
  assert.ok(preflightStepMatch, 'npm-publish must preflight selected native package records');
  const preflightStart = preflightStepMatch.index;
  const nativePublishCommands = [
    'node scripts/publish-npm.mjs --target=linux-x64 --skip-build --publish --skip-wrapper',
    'node scripts/publish-npm.mjs --target=windows --skip-build --publish --skip-wrapper',
    'node scripts/publish-npm.mjs --target=macos-x64 --skip-build --publish --skip-wrapper',
    'node scripts/publish-npm.mjs --target=macos --skip-build --publish --skip-wrapper'
  ];
  const nativePublishStarts = nativePublishCommands.map((command) => {
    const nativePublishMatch = publish.match(
      new RegExp(String.raw`^      - run: ${command.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}$`, 'm')
    );
    assert.ok(nativePublishMatch, `npm-publish must contain ${command}`);
    return nativePublishMatch.index;
  });

  const preflightEndStart = publish.indexOf('\n      - ', preflightStart + 1);
  const preflightEnd = preflightEndStart === -1 ? publish.length : preflightEndStart;
  const preflight = publish.slice(preflightStart, preflightEnd);
  nativePublishStarts.forEach((nativePublishStart, index) => {
    assert.ok(
      preflightStart < nativePublishStart,
      `native package availability preflight must run before ${nativePublishCommands[index]}`
    );
  });

  assert.match(
    preflight,
    /^          if output=\$\(npm view "\$package_name" name 2>&1\); then$/m
  );
  assert.match(preflight, /^          printf '%s\\n' "\$output"$/m);
  assert.match(preflight, /^          if ! grep -q 'E404' <<<"\$output"; then$/m);
  assert.match(
    preflight,
    /^          echo "::error::Package availability for \$package_name could not be verified; resolve the npm registry error before publishing\."$/m
  );
  assert.match(
    preflight,
    /then push a new patch-bumped signed tag\./,
    'the bootstrap hint must point at a patch bump, not a recovery tag'
  );
  assert.doesNotMatch(
    preflight,
    /RELEASE_MODE|recovery/,
    'preflight must not branch on a release mode'
  );

  // One release shape, so every native package is required every time.
  for (const packageName of [
    '@opencoven/cli-linux-x64',
    '@opencoven/cli-windows',
    '@opencoven/cli-macos',
    '@opencoven/cli-macos-x64'
  ]) {
    assert.match(
      preflight,
      new RegExp(
        String.raw`^          require_package\b[^\n]*${packageName.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}(?:\s|$)`,
        'm'
      ),
      `preflight must require ${packageName}`
    );
  }
});

test('release workflow publishes every package unconditionally', () => {
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  const dryRunStart = workflow.indexOf('  npm-dry-run:');
  const publishStart = workflow.indexOf('  npm-publish:');
  assert.ok(dryRunStart !== -1, 'npm-dry-run job must exist in release workflow');
  assert.ok(publishStart !== -1, 'npm-publish job must exist in release workflow');
  assert.ok(dryRunStart < publishStart, 'npm-dry-run must appear before npm-publish in release workflow');
  const dryRun = workflow.slice(dryRunStart, publishStart);
  const publish = workflow.slice(publishStart);

  assert.match(workflow, /npm-dry-run:[\s\S]*?needs: \[build-platform, verify-tag\]/);
  assert.match(
    publish,
    /needs: \[build-platform, npm-dry-run, performance-baseline, verify-tag\]/,
    'publish job must consume verified release context after the performance gate'
  );
  assert.doesNotMatch(
    publish,
    /name: Confirm expected partial npm state/,
    'no partial-registry-state assertion may remain'
  );
  // Every dry-run and publish step must be unconditional: with one release
  // shape there is nothing left to branch on, and a stray `if:` here would
  // silently skip a package and ship a wrapper pointing at a missing version.
  for (const target of ['linux-x64', 'windows', 'macos-x64', 'macos']) {
    assert.match(
      dryRun,
      new RegExp(String.raw`--target=${target} --skip-build --dry-run --skip-wrapper\s*\n\s*env:`),
      `${target} dry-run must be unconditional`
    );
    assert.match(
      publish,
      new RegExp(String.raw`--target=${target} --skip-build --publish --skip-wrapper\s*\n\s*env:`),
      `${target} publication must be unconditional`
    );
  }
  assert.doesNotMatch(
    workflow,
    /^\s*if: needs\.verify-tag\.outputs\./m,
    'no publish step may be gated on verify-tag release context'
  );
  assert.match(
    dryRun,
    /--wrapper-only --dry-run[\s\S]*COVEN_NPM_NATIVE_PACKAGE_SET/,
    'wrapper dry-run must use the verified historical package set'
  );
  assert.match(
    publish,
    /--wrapper-only --publish[\s\S]*COVEN_NPM_NATIVE_PACKAGE_SET/,
    'wrapper publication must happen after all selected native packages'
  );
  assert.doesNotMatch(
    workflow,
    /COVEN_NPM_VERSION: \$\{\{ github\.ref_name \}\}/,
    'publication must use the base npm version derived from verified tag context'
  );
  assert.match(
    workflow,
    /COVEN_NPM_VERSION: \$\{\{ needs\.verify-tag\.outputs\.npm_version \}\}/
  );
});

test('release workflow triggers only on signed v* tag pushes (no workflow_dispatch fallback)', () => {
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  assert.match(workflow, /on:\s*\n\s*push:\s*\n\s*tags:\s*\n\s*- 'v\*'/);
  assert.equal(
    /workflow_dispatch:/.test(workflow),
    false,
    'workflow_dispatch trigger must be removed so manual unsigned publishes are impossible'
  );
});

test('release workflow pins all third-party actions to immutable commit SHAs', () => {
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  const usesLines = workflow.split('\n').filter((line) => /^\s*-\s*uses:\s/.test(line));
  assert.ok(usesLines.length > 0, 'expected at least one `uses:` line in the release workflow');
  for (const line of usesLines) {
    const match = line.match(/uses:\s*([^@]+)@([^\s#]+)/);
    assert.ok(match, `could not parse uses line: ${line}`);
    const ref = match[2];
    assert.match(
      ref,
      /^[0-9a-f]{40}$/,
      `action ${match[1]} must be pinned to a 40-char commit SHA, found "${ref}" on line: ${line}`
    );
  }
});

test('release workflow concurrency keeps overlapping releases from interleaving', () => {
  const workflowPath = new URL(
    ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
    import.meta.url
  );
  const workflow = readFileSync(workflowPath, 'utf8');
  assert.match(workflow, /^concurrency:\s*\n\s*group:\s*release-npm/m);
  assert.match(workflow, /cancel-in-progress:\s*false/);
});

test('releasing guide sends a partial publication forward, not backward', () => {
  const guide = readFileSync(
    new URL(['..', 'docs', 'reference', 'releasing.md'].join('/'), import.meta.url),
    'utf8'
  );

  assert.match(guide, /Bump forward\./);
  assert.match(guide, /new patch-bumped signed tag/i);
  assert.match(guide, /never move or reuse/i);
  assert.match(guide, /npm forbids overwriting a published version/i);
  assert.doesNotMatch(
    guide,
    /-recovery\.N|-recovery\.1/,
    'the guide must not describe recovery tags'
  );
  assert.match(guide, /@opencoven\/cli-macos-x64/);
  assert.match(guide, /npm assigns `latest` to an initial public publish/);
  assert.match(guide, /NPM_CONFIG_TAG=bootstrap/);
  assert.match(guide, /npm trust github/);
});

test('secret guard unit tests run in local and tag-driven release gates', () => {
  const prepublish = readFileSync(
    new URL('test-cli-prepublish.mjs', import.meta.url),
    'utf8'
  );
  const workflow = readFileSync(
    new URL(
      ['..', '.github', 'workflows', 'release-npm.yml'].join('/'),
      import.meta.url
    ),
    'utf8'
  );

  assert.match(
    prepublish,
    /run\('python3', \['scripts\/check-secrets-test\.py'\]\)/,
    'local prepublish must prove the scanner regression suite before scanning'
  );
  assert.match(
    workflow,
    /python3 scripts\/check-secrets-test\.py/,
    'tag-driven release gates must prove the scanner regression suite before publishing'
  );
});

test('prepublish smoke has explicit dry-run version override and registry failure message', () => {
  const scriptPath = new URL('test-cli-prepublish.mjs', import.meta.url);
  const script = readFileSync(scriptPath, 'utf8');

  assert.match(script, /COVEN_NPM_DRY_RUN_VERSION/);
  assert.match(script, /Could not read current \$\{packageName\} version/);
  assert.match(script, /npm view timed out after/);
});

test('prepublish smoke rejects a missing dashboard tarball before running gates', () => {
  const fixture = mkdtempSync(path.join(tmpdir(), 'coven-dashboard-tarball-'));
  try {
    const scriptPath = fileURLToPath(new URL('test-cli-prepublish.mjs', import.meta.url));
    const missing = path.join(fixture, 'missing-dashboard.tgz');
    const childEnv = { ...process.env };
    delete childEnv.NODE_TEST_CONTEXT;
    const result = spawnSync(
      process.execPath,
      [
        scriptPath,
        '--target=unsupported-test-target',
        `--dashboard-tarball=${missing}`
      ],
      { encoding: 'utf8', env: childEnv }
    );

    assert.notEqual(result.status, 0);
    assert.match(
      `${result.stdout}\n${result.stderr}`,
      /dashboard tarball not found/
    );
  } finally {
    rmSync(fixture, { recursive: true, force: true });
  }
});

test('publish-npm entrypoint detection works with filesystem paths', () => {
  const scriptPath = fileURLToPath(new URL('publish-npm.mjs', import.meta.url));
  assert.equal(isMainModule(scriptPath, pathToFileURL(scriptPath).href), true);
  assert.equal(isMainModule(scriptPath, import.meta.url), false);
});

test('publish-npm uses Windows shell resolution for command shims', () => {
  const scriptPath = new URL('publish-npm.mjs', import.meta.url);
  const script = readFileSync(scriptPath, 'utf8');

  assert.match(script, /function spawnOptionsForCommand\(/);
  assert.match(script, /shell:\s*platform === 'win32'/);
  assert.match(script, /spawnSync\(command,\s*args,\s*\{\s*\.\.\.spawnOptionsForCommand\(\)/);
  assert.match(script, /spawnSync\('npm',\s*\['view'[\s\S]*?\.\.\.spawnOptionsForCommand\(\)/);
});

test('packageVersionPublished returns true only when npm prints the exact version back', () => {
  assert.equal(packageVersionPublished('@opencoven/cli', '0.0.49', () => ({ status: 0, stdout: '0.0.49\n', stderr: '' })), true);
});

test('packageVersionPublished returns false only for npm E404', () => {
  const e404 = 'npm error code E404\nnpm error 404 No match found for version 99.99.99\n';
  assert.equal(packageVersionPublished('@opencoven/cli', '99.99.99', () => ({ status: 1, stdout: '', stderr: e404 })), false);
});

test('packageVersionPublished refuses to guess when npm cannot answer', () => {
  // These used to return false, which let a publish proceed without knowing
  // whether it would overwrite an existing version (#805).
  for (const result of [
    { status: 1, stdout: '', stderr: 'npm error code ETIMEDOUT\nnpm error network request failed' },
    { status: 1, stdout: '', stderr: 'npm error code E403\nnpm error 403 Forbidden' },
    { status: 0, stdout: '', stderr: '' },
    { status: 0, stdout: '0.0.48\n', stderr: '' },
    { status: null, stdout: '', stderr: '' }
  ]) {
    assert.throws(
      () => packageVersionPublished('@opencoven/cli', '0.0.49', () => result),
      /npm view could not say whether it is already published/,
      JSON.stringify(result)
    );
  }
});

test('the release support policy gates every surface and the release line', () => {
  const support = loadReleaseSupport();
  assert.equal(support.supportedReleaseLine, '0.5');
  assert.deepEqual(
    Object.keys(support.packages).sort(),
    [...wrapperPackageNameList(), ...nativeTargetNamesForPackageSet('post-intel').map(targetPackageName)].sort(),
    'every package the release publishes must have a support state'
  );
  for (const packageName of Object.keys(support.packages)) {
    assertPublishableSurface(support, packageName);
  }
  assertSupportedReleaseLine(support, '0.5.0');
  assertSupportedReleaseLine(support, '0.0.0');
  assert.throws(() => assertSupportedReleaseLine(support, '0.4.11'), /supports the 0\.5\.x line, not 0\.4\.x/);
  assert.throws(() => assertSupportedReleaseLine(support, '0.6.0'), /supports the 0\.5\.x line, not 0\.6\.x/);
  assert.throws(() => assertSupportedReleaseLine(support, '0.5.0-rc.1'), /not a stable MAJOR\.MINOR\.PATCH/);
  assert.throws(() => assertPublishableSurface(support, '@opencoven/cli-linux-arm64'), /not listed in \.github\/release-support\.json/);
});

test('a blocked surface stays unpublishable whatever the package set says', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'release-support-'));
  try {
    const write = (packages) => {
      const file = path.join(dir, 'release-support.json');
      writeFileSync(file, JSON.stringify({ schemaVersion: 1, kind: 'coven.release-support', supportedReleaseLine: '0.4', packages }));
      return file;
    };
    const blocked = loadReleaseSupport(write({
      '@opencoven/cli': { state: 'supported' },
      '@opencoven/cli-macos-x64': {
        state: 'security-blocked',
        reason: 'unsigned helper',
        issue: 'https://github.com/OpenCoven/coven/issues/805'
      }
    }));
    assert.throws(
      () => assertPublishableSurface(blocked, '@opencoven/cli-macos-x64'),
      /marks it security-blocked \(unsigned helper; https:\/\/github\.com\/OpenCoven\/coven\/issues\/805\)/
    );
    assert.throws(
      () => loadReleaseSupport(write({ '@opencoven/cli': { state: 'support-disabled' } })),
      /with a reason and an OpenCoven issue URL/
    );
    assert.throws(() => loadReleaseSupport(write({ '@opencoven/cli': { state: 'experimental' } })), /must be "supported"/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('publish-npm.mjs checks support before writing any package', () => {
  const script = readFileSync(new URL('publish-npm.mjs', import.meta.url), 'utf8');
  const main = script.slice(script.indexOf('function main()'), script.indexOf('export function prepareDistRoot'));
  assert.match(main, /if \(!dryRun\) \{\s*assertSupportedReleaseLine\(support, version\);\s*\}/, 'a registry write must be on the supported line');
  assert.ok(main.indexOf('assertPublishableSurface(support, target.packageName)') > 0);
  assert.ok(
    main.indexOf('assertPublishableSurface(support, targets[targetName].packageName)') < main.indexOf('prepareDistRoot()'),
    'the wrapper natives must be checked before any package is prepared'
  );
});

test('SECURITY.md names the supported release line from the support policy', () => {
  const security = readFileSync(new URL('../SECURITY.md', import.meta.url), 'utf8');
  const { supportedReleaseLine } = loadReleaseSupport();
  assert.match(security, new RegExp(`\\(v${supportedReleaseLine.replace('.', '\\.')}\\.x\\s+as\\s+of\\s+this\\s+update\\)`));
});

test('publish-npm.mjs fails closed when a package version already exists', () => {
  const scriptPath = new URL('publish-npm.mjs', import.meta.url);
  const script = readFileSync(scriptPath, 'utf8');

  assert.match(script, /function publishPackage\(/);
  assert.match(script, /Refusing to publish because this package version already exists on npm/);
  assert.doesNotMatch(script, /Refusing to publish wrappers/);
  assert.match(script, /publishPackage\(target\.packageName/);
  assert.match(script, /publishPackage\(packageName/);
  assert.doesNotMatch(script, /Skipping \$\{packageName\}@\$\{version\}: already published/);
});
