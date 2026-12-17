import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { chmod, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import { register, verifyIds } from './benchmark-registration.mjs';

import {
  buildReport,
  collectBenchmarkScenarios,
  collectCoreScenarios,
  coreScenarioDefinitions,
  daemonSocketPath,
  externalSessionRequest,
  harnessSessionRequest,
  isolatedEnvironment,
  launchHarnessSession,
  prepareEventTail,
  measureEventTails,
  measureCapabilityReads,
  measureColdDaemonStarts,
  measureSessionLists,
  registerInputEvents,
  registerExternalSessions,
  runCommand,
  runHarnessOutputScenario,
  parseOptions,
  runScenario,
  runSocketScenario,
  sessionInputRequest,
  stopLiveSession,
  socketRequest,
  startDaemon,
  startDaemonMeasuringReadiness,
  stopDaemon,
  summarizeSamples,
  waitForDaemonSocketPath,
  waitForOutputEvent,
  waitForHealth
} from './benchmark-cli.mjs';

test('summarizeSamples omits tail percentiles that collapse onto the maximum', () => {
  // With only 5 samples the nearest-rank p95 and p99 both land on the last
  // (maximum) element, so reporting them as tail percentiles is misleading: they
  // are indistinguishable from maxMs.  They must be omitted below the support
  // threshold rather than echoing the max.
  assert.deepEqual(summarizeSamples([9, 1, 5, 3, 7]), {
    minMs: 1,
    medianMs: 5,
    p50Ms: 5,
    maxMs: 9
  });
});

test('summarizeSamples reports p95 only once enough samples support it', () => {
  const samples = Array.from({ length: 20 }, (_value, index) => index + 1);
  const summary = summarizeSamples(samples);
  // Nearest-rank p95 of 20 ascending samples is index ceil(20*0.95)-1 = 18 -> 19,
  // strictly below the maximum of 20, so it is now statistically distinguishable.
  assert.equal(summary.p95Ms, 19);
  assert.equal(summary.maxMs, 20);
  // 20 samples still cannot support p99 (its nearest rank is the max), so omit it.
  assert.equal(Object.hasOwn(summary, 'p99Ms'), false);
});

test('summarizeSamples reports p99 only when its rank clears the maximum', () => {
  const samples = Array.from({ length: 100 }, (_value, index) => index + 1);
  const summary = summarizeSamples(samples);
  // ceil(100*0.99)-1 = 98 -> 99, strictly below the maximum of 100.
  assert.equal(summary.p95Ms, 95);
  assert.equal(summary.p99Ms, 99);
  assert.equal(summary.maxMs, 100);
});

test('parseOptions requires a binary path', () => {
  assert.throws(() => parseOptions(['--iterations=3']), /--binary is required/);
});

test('parseOptions rejects a non-positive iteration count', () => {
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--iterations=0']),
    /--iterations must be a positive integer/
  );
});

test('parseOptions rejects unknown flags', () => {
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--interations=3']),
    /unknown option: --interations=3/
  );
});

test('parseOptions accepts an output path and explicit session fixture sizes', () => {
  assert.deepEqual(
    parseOptions([
      '--binary=/tmp/coven',
      '--iterations=3',
      '--output=/tmp/report.json',
      '--session-counts=100,1000,10000'
    ]),
    {
      binary: '/tmp/coven',
      iterations: 3,
      output: '/tmp/report.json',
      sessionCounts: [100, 1000, 10000],
      eventCounts: undefined
    }
  );
});

test('parseOptions rejects a missing output path', () => {
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--output']),
    /--output requires a path/
  );
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--output=']),
    /--output requires a path/
  );
});

test('parseOptions accepts space-separated option values', () => {
  assert.deepEqual(
    parseOptions([
      '--binary',
      '/tmp/coven',
      '--iterations',
      '3',
      '--output',
      '/tmp/report.json',
      '--session-counts',
      '100,1000'
    ]),
    {
      binary: '/tmp/coven',
      iterations: 3,
      output: '/tmp/report.json',
      sessionCounts: [100, 1000],
      eventCounts: undefined
    }
  );
});

test('parseOptions accepts event fixture sizes independently of session sizes', () => {
  const options = parseOptions([
    '--binary=/tmp/coven',
    '--session-counts=100,1000,10000',
    '--event-counts=100,1000'
  ]);
  assert.deepEqual(options.sessionCounts, [100, 1000, 10000]);
  assert.deepEqual(options.eventCounts, [100, 1000]);
});

test('parseOptions accepts space-separated event fixture sizes and none', () => {
  assert.deepEqual(
    parseOptions(['--binary=/tmp/coven', '--event-counts', '100,1000,10000']).eventCounts,
    [100, 1000, 10000]
  );
  assert.deepEqual(
    parseOptions(['--binary=/tmp/coven', '--event-counts=none']).eventCounts,
    []
  );
});

test('parseOptions rejects a missing or non-positive event fixture size', () => {
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--event-counts']),
    /--event-counts requires a value/
  );
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--event-counts=']),
    /--event-counts requires a value/
  );
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--event-counts=0']),
    /--event-counts must contain positive integers/
  );
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--event-counts=abc']),
    /--event-counts must contain positive integers/
  );
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--event-counts=100abc']),
    /--event-counts must contain positive integers/
  );
});

test('parseOptions accepts none as a core-only session fixture mode', () => {
  assert.deepEqual(
    parseOptions(['--binary=/tmp/coven', '--session-counts=none']).sessionCounts,
    []
  );
});

test('parseOptions rejects a missing session fixture size', () => {
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--session-counts']),
    /--session-counts requires a value/
  );
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--session-counts=']),
    /--session-counts requires a value/
  );
  assert.throws(
    () => parseOptions(['--binary=/tmp/coven', '--session-counts=100abc,1000']),
    /--session-counts must contain positive integers/
  );
});

test('buildReport omits the local binary path and fixture home', () => {
  const report = buildReport({
    binary: '/private/tmp/coven',
    fixtureHome: '/private/tmp/coven-home',
    iterations: 3,
    sessionCounts: [100],
    scenarios: { help: { samplesMs: [1], exitCodes: [0], summary: { minMs: 1 } }
    }
  });

  const serialized = JSON.stringify(report);
  assert.equal(report.schemaVersion, 1);
  assert.equal(report.options.iterations, 3);
  assert.deepEqual(report.options.sessionCounts, [100]);
  assert.doesNotMatch(serialized, /private\/tmp/);
});

test('buildReport includes a CI commit identifier when provided', () => {
  const report = buildReport({
    iterations: 1,
    sessionCounts: [],
    scenarios: {},
    environment: { GITHUB_SHA: 'abc123' }
  });

  assert.equal(report.commit, 'abc123');
});

test('coreScenarioDefinitions includes command startup and doctor scenarios', () => {
  assert.deepEqual(coreScenarioDefinitions('/tmp/coven'), [
    { id: 'help', command: '/tmp/coven', args: ['--help'], allowedExitCodes: [0] },
    { id: 'version', command: '/tmp/coven', args: ['--version'], allowedExitCodes: [0] },
    { id: 'doctor', command: '/tmp/coven', args: ['doctor'], allowedExitCodes: [0, 1] }
  ]);
});

test('collectCoreScenarios runs every core scenario with the requested iterations', () => {
  const calls = [];
  const scenarios = collectCoreScenarios({
    binary: '/tmp/coven',
    iterations: 2,
    env: { COVEN_HOME: '/fixture/home' },
    run: (definition) => {
      calls.push(definition);
      return { samplesMs: [1, 2], exitCodes: [0, 0], summary: { minMs: 1 } };
    }
  });

  assert.deepEqual(Object.keys(scenarios), ['help', 'version', 'doctor']);
  assert.equal(calls.length, 3);
  assert.deepEqual(calls.map((call) => call.iterations), [2, 2, 2]);
  assert.deepEqual(calls.map((call) => call.env), [
    { COVEN_HOME: '/fixture/home' },
    { COVEN_HOME: '/fixture/home' },
    { COVEN_HOME: '/fixture/home' }
  ]);
});

test('isolatedEnvironment replaces Coven and user-home paths', () => {
  const env = isolatedEnvironment('/fixture/coven-home', {
    PATH: '/fixture/bin',
    COVEN_HOME: '/real/coven-home',
    HOME: '/real/home',
    USERPROFILE: '/real/profile'
  });

  assert.deepEqual(env, {
    PATH: '/fixture/bin',
    COVEN_HOME: '/fixture/coven-home',
    HOME: '/fixture/coven-home/user-home',
    USERPROFILE: '/fixture/coven-home/user-home',
    XDG_CONFIG_HOME: '/fixture/coven-home/user-home/.config',
    XDG_CACHE_HOME: '/fixture/coven-home/user-home/.cache',
    XDG_STATE_HOME: '/fixture/coven-home/user-home/.local/state'
  });
});

test('daemonSocketPath reads the daemon socket from isolated metadata', async (t) => {
  const directory = await mkdtemp(join(tmpdir(), 'coven-benchmark-status-'));
  await writeFile(
    join(directory, 'daemon.json'),
    JSON.stringify({ pid: 42, socket: '/fixture/coven.sock' })
  );
  t.after(() => rm(directory, { recursive: true, force: true }));

  assert.equal(await daemonSocketPath(directory), '/fixture/coven.sock');
});

test('benchmark CLI emits a machine-readable core-scenario report', () => {
  const result = spawnSync(
    process.execPath,
    [
      'scripts/benchmark-cli.mjs',
      `--binary=${process.execPath}`,
      '--iterations=1',
      '--session-counts=none'
    ],
    { encoding: 'utf8' }
  );

  assert.equal(result.status, 0, result.stderr);
  const report = JSON.parse(result.stdout);
  assert.equal(report.schemaVersion, 1);
  assert.deepEqual(Object.keys(report.scenarios), ['help', 'version', 'doctor']);
});

test('benchmark CLI writes its report to the requested output path', async (t) => {
  const directory = await mkdtemp(join(tmpdir(), 'coven-benchmark-output-'));
  const output = join(directory, 'report.json');
  t.after(() => rm(directory, { recursive: true, force: true }));

  const result = spawnSync(
    process.execPath,
    [
      'scripts/benchmark-cli.mjs',
      `--binary=${process.execPath}`,
      '--iterations=1',
      '--session-counts=none',
      `--output=${output}`
    ],
    { encoding: 'utf8' }
  );

  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout, '');
  const report = JSON.parse(await readFile(output, 'utf8'));
  assert.equal(report.schemaVersion, 1);
});

test('benchmark CLI isolates the child Coven environment', async (t) => {
  const directory = await mkdtemp(join(tmpdir(), 'coven-benchmark-isolation-'));
  const binary = join(directory, 'fake-coven.mjs');
  await writeFile(
    binary,
    '#!/usr/bin/env node\nprocess.exit(process.env.COVEN_HOME === "/operator-state" ? 9 : 0);\n'
  );
  await chmod(binary, 0o755);
  t.after(() => rm(directory, { recursive: true, force: true }));

  const result = spawnSync(
    process.execPath,
    [
      'scripts/benchmark-cli.mjs',
      '--binary',
      binary,
      '--iterations',
      '1',
      '--session-counts=none'
    ],
    { encoding: 'utf8', env: { ...process.env, COVEN_HOME: '/operator-state' } }
  );

  assert.equal(result.status, 0, result.stderr);
  const report = JSON.parse(result.stdout);
  assert.deepEqual(report.scenarios.help.exitCodes, [0]);
});

test('README documents the non-gating benchmark invocation', async () => {
  const readme = await readFile('README.md', 'utf8');
  assert.match(readme, /benchmark-cli\.mjs/);
  assert.match(readme, /trend data/i);
});

test('runScenario preserves only timing and exit metadata', () => {
  const report = runScenario({
    command: process.execPath,
    args: ['--eval', 'process.exit(0)'],
    iterations: 2
  });

  assert.equal(report.samplesMs.length, 2);
  assert.deepEqual(Object.keys(report).sort(), ['exitCodes', 'samplesMs', 'summary']);
  assert.deepEqual(report.exitCodes, [0, 0]);
});

test('runScenario uses the supplied isolated environment', () => {
  const report = runScenario({
    command: process.execPath,
    args: ['--eval', "process.exit(process.env.COVEN_HOME === '/fixture/home' ? 0 : 7)"],
    iterations: 1,
    env: { ...process.env, COVEN_HOME: '/fixture/home' }
  });

  assert.deepEqual(report.exitCodes, [0]);
});

test('runCommand accepts an expected nonzero exit and preserves environment isolation', () => {
  const result = runCommand({
    command: process.execPath,
    args: ['--eval', "process.stdout.write('captured'); process.exit(process.env.COVEN_HOME === '/fixture/home' ? 1 : 7)"],
    allowedExitCodes: [1],
    env: { ...process.env, COVEN_HOME: '/fixture/home' }
  });

  assert.equal(result.status, 1);
  assert.equal(result.stdout, 'captured');
});

test('runCommand includes captured stderr when a lifecycle command fails', () => {
  assert.throws(
    () => runCommand({
      command: process.execPath,
      args: ['--eval', "process.stderr.write('fixture command failed\\n'); process.exit(7)"],
      env: process.env
    }),
    /command exited with 7: fixture command failed/
  );
});

test('runCommand times out hung lifecycle commands', () => {
  assert.throws(
    () => runCommand({
      command: process.execPath,
      args: ['--eval', 'setTimeout(() => {}, 10_000)'],
      env: process.env,
      timeoutMs: 25
    }),
    /ETIMEDOUT/
  );
});

test('startDaemon starts, resolves metadata, then waits for health', async () => {
  const calls = [];
  const socket = await startDaemon({
    binary: '/tmp/coven',
    covenHome: '/fixture/coven-home',
    env: { COVEN_HOME: '/fixture/coven-home' },
    run: (command) => calls.push(['run', command]),
    readSocket: async (home) => {
      calls.push(['readSocket', home]);
      return '/fixture/coven.sock';
    },
    wait: async (path, options) => calls.push(['wait', path, options])
  });

  assert.equal(socket, '/fixture/coven.sock');
  assert.deepEqual(calls, [
    [
      'run',
      {
        command: '/tmp/coven',
        args: ['daemon', 'start'],
        allowedExitCodes: [0],
        env: { COVEN_HOME: '/fixture/coven-home' }
      }
    ],
    ['readSocket', '/fixture/coven-home'],
    ['wait', '/fixture/coven.sock', { attempts: 100, delayMs: 25 }]
  ]);
});

test('stopDaemon shuts down through the same isolated command boundary', () => {
  const calls = [];
  stopDaemon({
    binary: '/tmp/coven',
    env: { COVEN_HOME: '/fixture/coven-home' },
    run: (command) => calls.push(command)
  });

  assert.deepEqual(calls, [
    {
      command: '/tmp/coven',
      args: ['daemon', 'stop'],
      allowedExitCodes: [0],
      env: { COVEN_HOME: '/fixture/coven-home' }
    }
  ]);
});

test('measureColdDaemonStarts uses a fresh home per sample and always stops it', async () => {
  const calls = [];
  const readyTimings = [1.25, 3.5];
  const report = await measureColdDaemonStarts({
    binary: '/tmp/coven',
    fixtureRoot: '/fixture/root',
    environment: { PATH: '/fixture/bin' },
    iterations: 2,
    makeDirectory: async (path) => calls.push(['mkdir', path]),
    start: async ({ covenHome, env }) => {
      calls.push(['start', covenHome, env.COVEN_HOME]);
      return {
        socketPath: `${covenHome}/coven.sock`,
        readyElapsedMs: readyTimings.shift(),
        completion: Promise.resolve({ status: 0 })
      };
    },
    stop: ({ covenHome, env }) => calls.push(['stop', covenHome, env.COVEN_HOME])
  });

  assert.deepEqual(report, {
    samplesMs: [1.25, 3.5],
    summary: {
      minMs: 1.25,
      medianMs: 2.375,
      p50Ms: 1.25,
      maxMs: 3.5
    }
  });
  assert.deepEqual(calls, [
    ['mkdir', '/fixture/root/d-0/user-home'],
    ['start', '/fixture/root/d-0', '/fixture/root/d-0'],
    ['stop', '/fixture/root/d-0', '/fixture/root/d-0'],
    ['mkdir', '/fixture/root/d-1/user-home'],
    ['start', '/fixture/root/d-1', '/fixture/root/d-1'],
    ['stop', '/fixture/root/d-1', '/fixture/root/d-1']
  ]);
});

test('startDaemonMeasuringReadiness stops the clock at the first healthy response', async () => {
  const order = [];
  let clock = 0n;
  const tick = (ms) => {
    clock += BigInt(ms) * 1_000_000n;
  };
  let finishCommand;
  const completion = new Promise((resolve) => {
    finishCommand = resolve;
  });

  const result = await startDaemonMeasuringReadiness({
    binary: '/tmp/coven',
    covenHome: '/fixture/coven-home',
    env: { COVEN_HOME: '/fixture/coven-home' },
    launch: (command) => {
      order.push(['launch', command.args.join(' ')]);
      // The real command keeps running (duplicate-daemon sweep) after health.
      return { child: null, completion };
    },
    resolveSocket: async (home) => {
      order.push(['resolveSocket', home]);
      tick(4);
      return '/fixture/coven.sock';
    },
    wait: async (path) => {
      order.push(['wait', path]);
      tick(6);
    },
    now: () => clock
  });

  assert.equal(result.socketPath, '/fixture/coven.sock');
  // 4ms resolving metadata + 6ms waiting for health, and nothing after.
  assert.equal(result.readyElapsedMs, 10);
  assert.deepEqual(order, [
    ['launch', 'daemon start'],
    ['resolveSocket', '/fixture/coven-home'],
    ['wait', '/fixture/coven.sock']
  ]);

  // Post-readiness command work is charged to nobody: it lands after the sample.
  tick(500);
  finishCommand({ status: 0 });
  await result.completion;
  assert.equal(result.readyElapsedMs, 10);
});

test('startDaemonMeasuringReadiness observes launch completion before polling readiness', async () => {
  const order = [];
  const completion = {
    catch() {
      order.push('observe-completion');
      return Promise.resolve();
    }
  };

  await startDaemonMeasuringReadiness({
    binary: '/tmp/coven',
    covenHome: '/fixture/coven-home',
    env: { COVEN_HOME: '/fixture/coven-home' },
    launch: () => ({ child: null, completion }),
    resolveSocket: async () => {
      assert.deepEqual(order, ['observe-completion']);
      return '/fixture/coven.sock';
    },
    wait: async () => {}
  });
});

test('startDaemonMeasuringReadiness kills the launch child when readiness fails', async () => {
  const signals = [];

  await assert.rejects(
    startDaemonMeasuringReadiness({
      binary: '/tmp/coven',
      covenHome: '/fixture/coven-home',
      env: { COVEN_HOME: '/fixture/coven-home' },
      launch: () => ({
        child: { kill: (signal) => signals.push(signal) },
        completion: Promise.resolve({ status: 0 })
      }),
      resolveSocket: async () => {
        throw new Error('daemon metadata did not appear');
      },
      wait: async () => {}
    }),
    /daemon metadata did not appear/
  );

  assert.deepEqual(signals, ['SIGKILL']);
});

test('measureColdDaemonStarts excludes post-readiness command work from samples', async () => {
  const order = [];
  const report = await measureColdDaemonStarts({
    binary: '/tmp/coven',
    fixtureRoot: '/fixture/root',
    environment: { PATH: '/fixture/bin' },
    iterations: 1,
    makeDirectory: async () => {},
    start: async () => ({
      socketPath: '/fixture/coven.sock',
      readyElapsedMs: 12.5,
      completion: Promise.resolve().then(() => order.push('command-completed'))
    }),
    stop: () => order.push('stop')
  });

  assert.deepEqual(report.samplesMs, [12.5]);
  // Completion is awaited, but only after the readiness sample is recorded,
  // and always before the daemon is stopped.
  assert.deepEqual(order, ['command-completed', 'stop']);
});

test('measureColdDaemonStarts still stops the daemon when readiness fails', async () => {
  const order = [];
  await assert.rejects(
    measureColdDaemonStarts({
      binary: '/tmp/coven',
      fixtureRoot: '/fixture/root',
      environment: { PATH: '/fixture/bin' },
      iterations: 1,
      makeDirectory: async () => {},
      start: async () => {
        throw new Error('daemon health did not become ready');
      },
      stop: () => order.push('stop')
    }),
    /daemon health did not become ready/
  );
  assert.deepEqual(order, ['stop']);
});

test('waitForDaemonSocketPath retries until daemon metadata is written', async () => {
  let attempts = 0;

  const socketPath = await waitForDaemonSocketPath('/fixture/coven-home', {
    attempts: 5,
    delayMs: 0,
    readSocket: async () => {
      attempts += 1;
      if (attempts < 3) throw new Error('ENOENT: no such file');
      return '/fixture/coven.sock';
    }
  });

  assert.equal(socketPath, '/fixture/coven.sock');
  assert.equal(attempts, 3);
});

test('waitForDaemonSocketPath reports the last failure after exhausting attempts', async () => {
  await assert.rejects(
    waitForDaemonSocketPath('/fixture/coven-home', {
      attempts: 2,
      delayMs: 0,
      readSocket: async () => {
        throw new Error('ENOENT: no such file');
      }
    }),
    /daemon metadata did not appear: ENOENT: no such file/
  );
});

test('registerExternalSessions seeds deterministic rows through the socket API', async () => {
  const calls = [];
  await registerExternalSessions({
    socketPath: '/fixture/coven.sock',
    count: 3,
    projectRoot: '/fixture/project',
    request: async (socketPath, request) => {
      calls.push([socketPath, request]);
      return { statusCode: 201, body: '{}' };
    }
  });

  assert.deepEqual(calls.map(([socketPath, request]) => [socketPath, request.path]), [
    ['/fixture/coven.sock', '/api/v1/sessions/external'],
    ['/fixture/coven.sock', '/api/v1/sessions/external'],
    ['/fixture/coven.sock', '/api/v1/sessions/external']
  ]);
  assert.deepEqual(
    calls.map(([, request]) => JSON.parse(request.body).id),
    ['benchmark-session-000001', 'benchmark-session-000002', 'benchmark-session-000003']
  );
});

test('registerExternalSessions limits concurrent fixture registration', async () => {
  let active = 0;
  let maximumActive = 0;
  let registered = 0;

  await registerExternalSessions({
    socketPath: '/fixture/coven.sock',
    count: 6,
    concurrency: 2,
    projectRoot: '/fixture/project',
    request: async () => {
      active += 1;
      maximumActive = Math.max(maximumActive, active);
      await new Promise((resolve) => setTimeout(resolve, 5));
      active -= 1;
      registered += 1;
      return { statusCode: 201, body: '{}' };
    }
  });

  assert.equal(registered, 6);
  assert.equal(maximumActive, 2);
});

test('runSocketScenario records only response timing and status metadata', async () => {
  const report = await runSocketScenario({
    socketPath: '/fixture/coven.sock',
    request: async () => ({ statusCode: 200, body: '[{"id":"fixture"}]' }),
    path: '/api/v1/sessions',
    iterations: 2
  });

  assert.equal(report.samplesMs.length, 2);
  assert.deepEqual(report.statusCodes, [200, 200]);
  assert.deepEqual(Object.keys(report).sort(), ['samplesMs', 'statusCodes', 'summary']);
});

test('measureSessionLists isolates every requested fixture size', async () => {
  const calls = [];
  const reports = await measureSessionLists({
    binary: '/tmp/coven',
    fixtureRoot: '/fixture/root',
    sessionCounts: [2, 3],
    fixtureConcurrency: 2,
    environment: { PATH: '/fixture/bin' },
    makeDirectory: async (path) => calls.push(['mkdir', path]),
    start: async ({ covenHome, env }) => {
      calls.push(['start', covenHome, env.COVEN_HOME]);
      return `${covenHome}/coven.sock`;
    },
    seed: async ({ count, socketPath, concurrency }) =>
      calls.push(['seed', count, socketPath, concurrency]),
    measure: async ({ socketPath, path, validateResponse }) => {
      if (path === '/api/v1/overview') {
        const count = socketPath.includes('/s-2/') ? 2 : 3;
        validateResponse(JSON.stringify({ open_sessions: count }));
        assert.throws(() => validateResponse('{}'), /unexpected open session count/);
      }
      calls.push(['measure', socketPath, path]);
      return {
        samplesMs: [1],
        statusCodes: [200],
        summary: { minMs: 1 },
        socketPath
      };
    },
    stop: ({ covenHome }) => calls.push(['stop', covenHome])
  });

  assert.deepEqual(Object.keys(reports), ['sessions_2', 'overview_2', 'sessions_3', 'overview_3']);
  assert.deepEqual(calls, [
    ['mkdir', '/fixture/root/s-2/user-home'],
    ['start', '/fixture/root/s-2', '/fixture/root/s-2'],
    ['seed', 2, '/fixture/root/s-2/coven.sock', 2],
    ['measure', '/fixture/root/s-2/coven.sock', '/api/v1/sessions?limit=100'],
    ['measure', '/fixture/root/s-2/coven.sock', '/api/v1/overview'],
    ['stop', '/fixture/root/s-2'],
    ['mkdir', '/fixture/root/s-3/user-home'],
    ['start', '/fixture/root/s-3', '/fixture/root/s-3'],
    ['seed', 3, '/fixture/root/s-3/coven.sock', 2],
    ['measure', '/fixture/root/s-3/coven.sock', '/api/v1/sessions?limit=100'],
    ['measure', '/fixture/root/s-3/coven.sock', '/api/v1/overview'],
    ['stop', '/fixture/root/s-3']
  ]);
});

test('measureCapabilityReads uses a short socket-safe fixture home', async () => {
  const calls = [];
  let releaseHotRead;
  let hotReadStarted;
  const hotReadStartedPromise = new Promise((resolve) => {
    hotReadStarted = resolve;
  });
  const reportPromise = measureCapabilityReads({
    binary: '/tmp/coven',
    fixtureRoot: '/fixture/root',
    environment: { PATH: '/fixture/bin' },
    iterations: 2,
    makeDirectory: async (path) => calls.push(['mkdir', path]),
    start: async ({ covenHome, env }) => {
      calls.push(['start', covenHome, env.COVEN_HOME]);
      return `${covenHome}/coven.sock`;
    },
    measure: async ({ socketPath, path, iterations }) => {
      calls.push(['measure', socketPath, path, iterations]);
      if (iterations === 2) {
        hotReadStarted();
        await new Promise((resolve) => {
          releaseHotRead = resolve;
        });
      }
      return { samplesMs: [1], statusCodes: [200], summary: { minMs: 1 } };
    },
    stop: ({ covenHome }) => calls.push(['stop', covenHome])
  });

  await hotReadStartedPromise;
  assert.equal(calls.some(([name]) => name === 'stop'), false);
  releaseHotRead();
  const report = await reportPromise;

  assert.deepEqual(report, { samplesMs: [1], statusCodes: [200], summary: { minMs: 1 } });
  assert.deepEqual(calls, [
    ['mkdir', '/fixture/root/k/user-home'],
    ['start', '/fixture/root/k', '/fixture/root/k'],
    ['measure', '/fixture/root/k/coven.sock', '/api/v1/capabilities/harnesses', 1],
    ['measure', '/fixture/root/k/coven.sock', '/api/v1/capabilities/harnesses', 2],
    ['stop', '/fixture/root/k']
  ]);
});

test('collectBenchmarkScenarios merges core and daemon fixture reports', async () => {
  const calls = [];
  const scenarios = await collectBenchmarkScenarios({
    options: { binary: '/tmp/coven', iterations: 2, sessionCounts: [2] },
    fixtureRoot: '/fixture/root',
    environment: { PATH: '/fixture/bin' },
    makeDirectory: async (path) => calls.push(['mkdir', path]),
    collectCore: ({ env }) => {
      calls.push(['core', env.COVEN_HOME]);
      return { help: { samplesMs: [1], exitCodes: [0], summary: { minMs: 1 } } };
    },
    measureColdStarts: async (input) => {
      calls.push(['cold-start', input.fixtureRoot, input.iterations]);
      return { samplesMs: [6], summary: { p50Ms: 6, p95Ms: 6, p99Ms: 6 } };
    },
    measureHarness: async (input) => {
      calls.push(['harness', input.fixtureRoot, input.iterations]);
      return { samplesMs: [3], statusCodes: [201], summary: { minMs: 3 } };
    },
    measureEvents: async (input) => {
      calls.push(['events', input.fixtureRoot, input.eventCounts]);
      return { event_tail_2: { samplesMs: [4], statusCodes: [200], summary: { minMs: 4 } } };
    },
    measureLists: async (input) => {
      calls.push(['lists', input.fixtureRoot, input.sessionCounts]);
      return { sessions_2: { samplesMs: [2], statusCodes: [200], summary: { minMs: 2 } } };
    },
    measureCapabilities: async (input) => {
      calls.push(['capabilities', input.fixtureRoot, input.iterations]);
      return { samplesMs: [5], statusCodes: [200], summary: { minMs: 5 } };
    }
  });

  assert.deepEqual(Object.keys(scenarios), [
    'help',
    'daemon_cold_start',
    'harness_first_output',
    'event_tail_2',
    'sessions_2',
    'capabilities_hot'
  ]);
  assert.deepEqual(calls, [
    ['mkdir', '/fixture/root/c/user-home'],
    ['core', '/fixture/root/c'],
    ['cold-start', '/fixture/root', 2],
    ['harness', '/fixture/root', 2],
    ['events', '/fixture/root', [2]],
    ['lists', '/fixture/root', [2]],
    ['capabilities', '/fixture/root', 2]
  ]);
});

test('collectBenchmarkScenarios records warmed capability reads', async () => {
  const calls = [];
  const scenarios = await collectBenchmarkScenarios({
    options: { binary: '/tmp/coven', iterations: 2, sessionCounts: [2] },
    fixtureRoot: '/fixture/root',
    environment: { PATH: '/fixture/bin' },
    makeDirectory: async () => {},
    collectCore: () => ({ help: { samplesMs: [1], exitCodes: [0], summary: { minMs: 1 } } }),
    measureColdStarts: async () => ({ samplesMs: [6], summary: { p50Ms: 6 } }),
    measureHarness: async () => ({ samplesMs: [3], statusCodes: [201], summary: { minMs: 3 } }),
    measureEvents: async () => ({ event_tail_2: { samplesMs: [4], statusCodes: [200], summary: { minMs: 4 } } }),
    measureLists: async () => ({ sessions_2: { samplesMs: [2], statusCodes: [200], summary: { minMs: 2 } } }),
    measureCapabilities: async (input) => {
      calls.push([input.fixtureRoot, input.iterations]);
      return { samplesMs: [5], statusCodes: [200], summary: { minMs: 5 } };
    }
  });

  assert.deepEqual(scenarios.capabilities_hot, {
    samplesMs: [5],
    statusCodes: [200],
    summary: { minMs: 5 }
  });
  assert.deepEqual(calls, [['/fixture/root', 2]]);
});

test('external session fixture request uses the versioned sessions endpoint', () => {
  const request = externalSessionRequest({
    id: 'fixture-session-1',
    projectRoot: '/fixture/project'
  });

  assert.equal(request.path, '/api/v1/sessions/external');
  assert.equal(request.method, 'POST');
  assert.deepEqual(JSON.parse(request.body), {
    id: 'fixture-session-1',
    projectRoot: '/fixture/project',
    harness: 'benchmark-fixture',
    title: 'Benchmark fixture session'
  });
});

test('harness session fixture request uses the public launch endpoint', () => {
  const request = harnessSessionRequest({ projectRoot: '/fixture/project' });

  assert.equal(request.path, '/api/v1/sessions');
  assert.equal(request.method, 'POST');
  assert.deepEqual(JSON.parse(request.body), {
    projectRoot: '/fixture/project',
    cwd: '/fixture/project',
    harness: 'codex',
    launchMode: 'nonInteractive',
    prompt: 'Benchmark fixture prompt',
    title: 'Benchmark harness fixture'
  });
});

test('session input fixture request records safe input through the public API', () => {
  const request = sessionInputRequest('session-1', 7);

  assert.equal(request.method, 'POST');
  assert.equal(request.path, '/api/v1/sessions/session-1/input');
  assert.deepEqual(JSON.parse(request.body), { data: 'Benchmark event 000007\n' });
});

test('registerInputEvents seeds deterministic session events through the input API', async () => {
  const calls = [];
  await registerInputEvents({
    socketPath: '/fixture/coven.sock',
    sessionId: 'session-1',
    count: 3,
    request: async (socketPath, request) => {
      calls.push([socketPath, request]);
      return { statusCode: 202, body: '{"accepted":true}' };
    }
  });

  assert.deepEqual(calls.map(([socketPath, request]) => [socketPath, request.path]), [
    ['/fixture/coven.sock', '/api/v1/sessions/session-1/input'],
    ['/fixture/coven.sock', '/api/v1/sessions/session-1/input'],
    ['/fixture/coven.sock', '/api/v1/sessions/session-1/input']
  ]);
  assert.deepEqual(
    calls.map(([, request]) => JSON.parse(request.body).data),
    ['Benchmark event 000001\n', 'Benchmark event 000002\n', 'Benchmark event 000003\n']
  );
});

test('prepareEventTail advances a large fixture to its final bounded page', async () => {
  const paths = [];
  const path = await prepareEventTail({
    socketPath: '/fixture/coven.sock',
    sessionId: 'session-1',
    count: 2_500,
    request: async (_socketPath, request) => {
      paths.push(request.path);
      if (paths.length === 1) {
        return {
          statusCode: 200,
          body: JSON.stringify({ events: Array(1000).fill({ kind: 'input' }), nextCursor: { afterSeq: 1000 } })
        };
      }
      return {
        statusCode: 200,
        body: JSON.stringify({ events: Array(500).fill({ kind: 'input' }), nextCursor: { afterSeq: 1500 } })
      };
    }
  });

  assert.deepEqual(paths, [
    '/api/v1/sessions/session-1/events?limit=1000',
    '/api/v1/sessions/session-1/events?afterSeq=1000&limit=500'
  ]);
  assert.equal(path, '/api/v1/sessions/session-1/events?afterSeq=1500&limit=1000');
});

test('launchHarnessSession returns the daemon-assigned session id', async () => {
  const id = await launchHarnessSession({
    socketPath: '/fixture/coven.sock',
    projectRoot: '/fixture/project',
    request: async (_socketPath, request) => {
      assert.equal(request.path, '/api/v1/sessions');
      return { statusCode: 201, body: JSON.stringify({ id: 'event-session-1' }) };
    }
  });

  assert.equal(id, 'event-session-1');
});

test('measureEventTails isolates each event scale and cleans up its live session', async () => {
  const calls = [];
  const reports = await measureEventTails({
    binary: '/tmp/coven',
    fixtureRoot: '/fixture/root',
    eventCounts: [2, 3],
    environment: { PATH: '/fixture/bin' },
    makeDirectory: async (path) => calls.push(['mkdir', path]),
    createFixture: async (_root, environment) => ({ ...environment, PATH: '/fixture/event-bin' }),
    start: async ({ covenHome, env }) => {
      calls.push(['start', covenHome, env.PATH]);
      return `${covenHome}/coven.sock`;
    },
    launch: async ({ socketPath }) => {
      calls.push(['launch', socketPath]);
      return `session-${calls.filter(([kind]) => kind === 'launch').length}`;
    },
    seed: async ({ sessionId, count }) => calls.push(['seed', sessionId, count]),
    prepare: async ({ sessionId, count }) => {
      calls.push(['prepare', sessionId, count]);
      return `/api/v1/sessions/${sessionId}/events?limit=${count}`;
    },
    measure: async ({ path }) => {
      calls.push(['measure', path]);
      return { samplesMs: [1], statusCodes: [200], summary: { minMs: 1 } };
    },
    finish: async ({ socketPath, sessionId }) => calls.push(['finish', socketPath, sessionId]),
    stop: ({ covenHome }) => calls.push(['stop', covenHome])
  });

  assert.deepEqual(Object.keys(reports), ['event_tail_2', 'event_tail_3']);
  assert.deepEqual(calls, [
    ['mkdir', '/fixture/root/e-2/user-home'],
    ['start', '/fixture/root/e-2', '/fixture/event-bin'],
    ['launch', '/fixture/root/e-2/coven.sock'],
    ['seed', 'session-1', 2],
    ['prepare', 'session-1', 2],
    ['measure', '/api/v1/sessions/session-1/events?limit=2'],
    ['finish', '/fixture/root/e-2/coven.sock', 'session-1'],
    ['stop', '/fixture/root/e-2'],
    ['mkdir', '/fixture/root/e-3/user-home'],
    ['start', '/fixture/root/e-3', '/fixture/event-bin'],
    ['launch', '/fixture/root/e-3/coven.sock'],
    ['seed', 'session-2', 3],
    ['prepare', 'session-2', 3],
    ['measure', '/api/v1/sessions/session-2/events?limit=3'],
    ['finish', '/fixture/root/e-3/coven.sock', 'session-2'],
    ['stop', '/fixture/root/e-3']
  ]);
});

test('stopLiveSession sends the public kill request', async () => {
  await stopLiveSession({
    socketPath: '/fixture/coven.sock',
    sessionId: 'session-1',
    request: async (_socketPath, request) => {
      assert.deepEqual(request, { method: 'POST', path: '/api/v1/sessions/session-1/kill' });
      return { statusCode: 202, body: '{"accepted":true}' };
    }
  });
});

test('stopLiveSession accepts the typed already-gone kill boundary', async () => {
  await stopLiveSession({
    socketPath: '/fixture/coven.sock',
    sessionId: 'session-1',
    request: async () => ({
      statusCode: 409,
      body: JSON.stringify({ error: { code: 'session_not_live' } })
    })
  });
});

test('stopLiveSession rejects an unrelated conflict', async () => {
  await assert.rejects(
    stopLiveSession({
      socketPath: '/fixture/coven.sock',
      sessionId: 'session-1',
      request: async () => ({
        statusCode: 409,
        body: JSON.stringify({ error: { code: 'session_handoff_active' } })
      })
    }),
    /live fixture stop returned 409/
  );
});

test('waitForOutputEvent resolves only after an output event is recorded', async () => {
  const paths = [];
  let reads = 0;
  await waitForOutputEvent('/fixture/coven.sock', 'session-1', {
    attempts: 3,
    delayMs: 0,
    request: async (_socketPath, request) => {
      paths.push(request.path);
      reads += 1;
      return {
        statusCode: 200,
        body: JSON.stringify({
          events: reads === 2 ? [{ kind: 'output' }] : [{ kind: 'exit' }],
          nextCursor: { afterSeq: reads * 10 }
        })
      };
    }
  });

  assert.deepEqual(paths, [
    '/api/v1/sessions/session-1/events?limit=1',
    '/api/v1/sessions/session-1/events?afterSeq=10&limit=1'
  ]);
});

test('runHarnessOutputScenario measures launch through first output event', async () => {
  const calls = [];
  const report = await runHarnessOutputScenario({
    socketPath: '/fixture/coven.sock',
    projectRoot: '/fixture/project',
    iterations: 2,
    request: async (_socketPath, request) => {
      calls.push(request);
      return { statusCode: 201, body: JSON.stringify({ id: `session-${calls.length}` }) };
    },
    wait: async (socketPath, sessionId, options) => {
      calls.push({ socketPath, sessionId, options });
    }
  });

  assert.deepEqual(report.statusCodes, [201, 201]);
  assert.equal(report.samplesMs.length, 2);
  assert.equal(calls[0].path, '/api/v1/sessions');
  assert.equal(calls[1].socketPath, '/fixture/coven.sock');
  assert.equal(calls[1].sessionId, 'session-1');
  assert.equal(calls[1].options.attempts, 100);
  assert.equal(calls[1].options.delayMs, 25);
});

test('socketRequest sends an external-session fixture over a local socket', async (t) => {
  const directory = await mkdtemp(join(tmpdir(), 'coven-benchmark-test-'));
  const socketPath = join(directory, 'daemon.sock');
  const server = createServer((request, response) => {
    let body = '';
    request.setEncoding('utf8');
    request.on('data', (chunk) => {
      body += chunk;
    });
    request.on('end', () => {
      assert.equal(request.method, 'POST');
      assert.equal(request.url, '/api/v1/sessions/external');
      assert.equal(JSON.parse(body).id, 'fixture-session-1');
      response.writeHead(201, { 'content-type': 'application/json' });
      response.end('{"ok":true}');
    });
  });

  await new Promise((resolve) => server.listen(socketPath, resolve));
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve));
    await rm(directory, { recursive: true, force: true });
  });

  const response = await socketRequest(socketPath, externalSessionRequest({
    id: 'fixture-session-1',
    projectRoot: '/fixture/project'
  }));

  assert.deepEqual(response, { statusCode: 201, body: '{"ok":true}' });
});

test('socketRequest rejects a truncated response instead of leaving a pending worker', { timeout: 5000 }, async (t) => {
  const directory = await mkdtemp(join(tmpdir(), 'coven-short-'));
  const socketPath = join(directory, 'daemon.sock');
  const server = createServer((_request, response) => {
    response.socket.end('HTTP/1.1 201 Created\r\nContent-Length: 100\r\n\r\n{}');
  });
  await new Promise((resolve) => server.listen(socketPath, resolve));
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve));
    await rm(directory, { recursive: true, force: true });
  });
  await assert.rejects(socketRequest(socketPath, externalSessionRequest({
    id: 'partial', projectRoot: directory
  })), /aborted|reset/i);
});

test('socketRequest rejects when a local daemon request stalls', async (t) => {
  const directory = await mkdtemp(join(tmpdir(), 'coven-benchmark-timeout-'));
  const socketPath = join(directory, 'daemon.sock');
  const server = createServer(() => {});

  await new Promise((resolve) => server.listen(socketPath, resolve));
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve));
    await rm(directory, { recursive: true, force: true });
  });

  await assert.rejects(
    socketRequest(socketPath, { method: 'GET', path: '/api/v1/health', timeoutMs: 25 }),
    /socket request timed out after 25ms/
  );
});

test('waitForHealth resolves after the local daemon health response', async (t) => {
  const directory = await mkdtemp(join(tmpdir(), 'coven-benchmark-health-'));
  const socketPath = join(directory, 'daemon.sock');
  const server = createServer((request, response) => {
    assert.equal(request.method, 'GET');
    assert.equal(request.url, '/api/v1/health');
    response.writeHead(200, { 'content-type': 'application/json' });
    response.end('{"ok":true}');
  });

  await new Promise((resolve) => server.listen(socketPath, resolve));
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve));
    await rm(directory, { recursive: true, force: true });
  });

  await waitForHealth(socketPath, { attempts: 1, delayMs: 0 });
});

test('refills completed slots and records failures without skipping later IDs', async () => {
  const calls = [];
  let release;
  const slow = new Promise(resolve => { release = resolve; });
  const result = await register({
    clients: 2, count: 5, projectRoot: '/fixture',
    request: async ({ body }) => {
      const { id, projectRoot } = JSON.parse(body);
      calls.push(id);
      assert.equal(projectRoot, '/fixture');
      if (id === 'writer-2-1') await slow;
      if (id === 'writer-2-2') throw new Error('connection closed');
      if (id === 'writer-2-3') {
        release();
        return { statusCode: 500, body: '{"error":{"code":"internal_error"}}' };
      }
      return { statusCode: 201, body: JSON.stringify({ id }) };
    }
  });
  assert.deepEqual(calls, [1, 2, 3, 4, 5].map(i => `writer-2-${i}`));
  assert.equal(result.successes, 3);
  assert.equal(result.samples.length, 5);
  assert.match(result.samples[0].error, /connection closed/);
  assert.ok(result.samples.some(s => s.status === 500));
  const rows = [5, 4, 1].map(i => ({ id: `writer-2-${i}` }));
  verifyIds(result.samples, rows);
  assert.throws(() => verifyIds(result.samples, rows.slice(1)));
  assert.throws(() => verifyIds(result.samples, [...rows, rows[0]]));
  assert.throws(() => verifyIds(result.samples, [...rows, { id: 'writer-2-3' }]));
});

test('rejects an acknowledgement naming a different session', () => {
  assert.throws(() => verifyIds([{ id: 'a', status: 201, returned: 'b' }], [{ id: 'a' }]));
});
