import assert from 'node:assert/strict';
import test from 'node:test';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createCommandRunner } from './user-journey-e2e.mjs';
import { observeFirstStart, verifyExchange } from './packaged-recovery.mjs';

const id = 'sample';
function exchange(enter) {
  return [
    ['output', 'fixture ready\r\n'],
    ['input', `turn 1${enter}`],
    ['output', 'turn 1\r\nreply '],
    ['output', '1 done\r\n'],
    ['input', `turn 2${enter}`],
    ['output', 'reply 2 done\n'],
    ['kill', null],
    ['exit', null]
  ].map(([kind, data], seq) => ({
    seq, session_id: id, kind,
    payload_json: JSON.stringify(data === null ? { status: kind === 'kill' ? 'killed' : 'failed' } : { data })
  }));
}

const rows = exchange('\n');

test('accepts split output and ignores PTY input echo', () => {
  verifyExchange(id, rows, 2, 'linux');
});

test('ConPTY turns preserve the exact Enter key in durable input', () => {
  const conpty = exchange('\r');
  verifyExchange(id, conpty, 2, 'win32');
  assert.throws(() => verifyExchange(id, rows, 2, 'win32'));
  assert.throws(() => verifyExchange(id, conpty, 2, 'linux'));
});

test('rejects loss, duplication, reordering, foreign events and premature exit', () => {
  const payload = (index, data) => rows.map((row, i) =>
    i === index ? { ...row, payload_json: JSON.stringify({ data }) } : row);
  for (const bad of [
    rows.filter(row => row.kind !== 'input'),
    rows.filter(row => row.seq !== 3),
    payload(4, 'turn 1\n'),
    payload(5, 'reply 2 done\nreply 2 done\n'),
    payload(5, 'turn 2\n'),
    payload(5, 'reply 1 done\n'),
    rows.map((row, i) => i === 2 ? { ...row, seq: 1 } : row),
    rows.map((row, i) => i === 5 ? { ...row, session_id: 'other' } : row),
    rows.filter(row => row.kind !== 'kill'),
    rows.slice(0, -1),
    payload(6, 'missing status'),
    payload(7, 'missing status'),
    [...rows.slice(0, 5), { ...rows[7], seq: 5 }, { ...rows[5], seq: 6 }]
  ]) assert.throws(() => verifyExchange(id, bad, 2, 'linux'));
});

test('history failures identify the invariant without reporting private data', () => {
  const changed = (index, data) => rows.map((row, i) =>
    i === index ? { ...row, payload_json: JSON.stringify({ data }) } : row);
  const late = data => [
    ...rows.slice(0, 7),
    { ...rows[0], seq: 7, payload_json: JSON.stringify({ data }) },
    { ...rows[7], seq: 8 }
  ];
  for (const [bad, reason] of [
    [changed(1, 'private input'), 'input-mismatch'],
    [changed(5, 'private output'), 'reply-mismatch'],
    [late('private output'), 'output-after-kill'],
    [late('\x1b[?25h'), 'cursor-show-after-kill'],
    [late('\x1b[?25hprivate output'), 'output-after-kill'],
    [rows.slice(0, -1), 'exit-count']
  ]) assert.throws(() => verifyExchange(id, bad, 2, 'linux'), { message: reason });
});

test('first Windows start retains only bounded startup timings before cleanup', t => {
  const parent = mkdtempSync(join(tmpdir(), 'oc-'));
  t.after(() => rmSync(parent, { recursive: true, force: true }));
  const home = join(parent, 'h');
  mkdirSync(home);
  const log = join(home, 'daemon-recovery.log');
  const rows = [
    'startup_budget phase=before-spawn remaining_ms=4920',
    'startup_budget phase=after-spawn remaining_ms=250',
    'startup_checkpoint phase=daemon-store-begin elapsed_ms=15 prior_observer_ms=2 interval_us=13000'
  ];
  const calls = [];
  const runner = createCommandRunner({
    logger: {}, platform: 'win32',
    spawnSyncImpl(command, args, options) {
      calls.push(options.stdio);
      writeFileSync(log, [
        '[old] startup_budget phase=after-spawn remaining_ms=777',
        'x'.repeat(16 * 1024),
        ...rows.map(row => '[private timestamp] ' + row),
        '[time] startup_checkpoint phase=private elapsed_ms=123',
        '[time] startup_checkpoint phase=daemon-store-begin elapsed_ms=2 prior_observer_ms=3',
        '[time] startup_budget phase=before-spawn remaining_ms=1 private',
        '[time] startup_failure pid=123 attempt=' + 'a'.repeat(64) + ' code=mobile-configuration',
        'private prompt and path ' + home
      ].join('\r\n'));
      return { status: 1 };
    }
  });
  const first = observeFirstStart(runner, parent, home);
  assert.throws(() => first.runDaemonStart('private.cmd', {}), /exited with 1/);
  rmSync(log);
  assert.deepEqual(calls, ['inherit']);
  assert.equal(first.startup.status, 'failed');
  assert.ok(Number.isSafeInteger(first.startup.elapsedMs));
  assert.deepEqual(first.startup.observations, rows);
  assert.doesNotMatch(JSON.stringify(first.startup), /private|777|pid=|attempt=|mobile-configuration/);
  assert.equal(runner.startup, undefined);
  const original = first.startup;
  assert.throws(() => first.runDaemonStart('retry.cmd', {}), /exited with 1/);
  assert.equal(first.startup, original);
});

test('unavailable startup diagnostics preserve the command result and original failure', () => {
  const result = {};
  const error = new Error('private command failure');
  for (const failed of [false, true]) {
    const runner = { runDaemonStart() {
      if (failed) throw error;
      return result;
    } };
    const fail = () => { throw new Error('private reader failure'); };
    const first = observeFirstStart(runner, 'unused', 'unused', failed ? () => fail : fail);
    if (failed) assert.throws(() => first.runDaemonStart(), e => e === error);
    else assert.equal(first.runDaemonStart(), result);
    assert.equal(first.startup.status, failed ? 'failed' : 'passed');
    assert.equal(first.startup.observations, null);
    assert.doesNotMatch(JSON.stringify(first.startup), /private/);
  }
});
