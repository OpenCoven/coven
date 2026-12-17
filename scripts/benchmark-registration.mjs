// Run a fixed amount of work at a constant concurrency, including the slow tail.
// Each trial owns a new daemon home. Keep diagnostics outside the timed interval.
import assert from 'node:assert/strict';
import { mkdir, mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { isMainModule } from './script-entrypoint.mjs';
import {
  externalSessionRequest, isolatedEnvironment, socketRequest, startDaemon,
  stopDaemon, summarizeSamples
} from './benchmark-cli.mjs';

export async function register({ clients, count, projectRoot, request }) {
  assert.ok(Number.isSafeInteger(clients) && clients > 0 && clients <= 64);
  // A single list response must cover every possible acknowledgement.
  assert.ok(Number.isSafeInteger(count) && count >= clients && count <= 1000);
  const samples = [];
  let next = 0;
  const started = performance.now();
  async function worker() {
    while (next < count) {
      const id = `writer-${clients}-${++next}`;
      const call = externalSessionRequest({ id, projectRoot });
      const before = performance.now();
      try {
        const response = await request(call);
        const ms = performance.now() - before;
        const body = JSON.parse(response.body);
        samples.push({ id, ms, status: response.statusCode, returned: body.id, error: body.error });
      } catch (error) {
        samples.push({ id, ms: performance.now() - before, error: String(error) });
      }
    }
  }
  await Promise.all(Array.from({ length: clients }, worker));
  const elapsedMs = performance.now() - started;
  const accepted = samples.filter(s => s.status === 201 && s.returned === s.id);
  return {
    clients, count, elapsedMs, samples,
    successes: accepted.length,
    throughput: accepted.length * 1000 / elapsedMs,
    latency: summarizeSamples(samples.map(s => s.ms))
  };
}

export function verifyIds(samples, sessions) {
  const acknowledged = samples.filter(s => s.status === 201).map(s => {
    assert.equal(s.returned, s.id);
    return s.id;
  });
  assert.equal(new Set(acknowledged).size, acknowledged.length);
  assert.deepEqual(sessions.map(s => s.id).sort(), acknowledged.sort());
}

async function trial(binary, clients) {
  const covenHome = await mkdtemp(join(tmpdir(), 'coven-reg-'));
  const env = isolatedEnvironment(covenHome, { PATH: '/usr/bin:/bin:/usr/sbin:/sbin', TMPDIR: tmpdir() });
  const options = { binary, covenHome, env };
  let socket;
  let passed = false;
  try {
    await mkdir(env.HOME);
    socket = await startDaemon(options);
    const request = call => socketRequest(socket, call);
    const result = await register({ clients, count: 1000, projectRoot: covenHome, request });
    console.log(JSON.stringify(result));
    async function check() {
      const response = await request({ method: 'GET', path: '/api/v1/sessions?limit=1000&includeArchived=true' });
      assert.equal(response.statusCode, 200);
      const page = JSON.parse(response.body);
      assert.equal(page.next_cursor, null, 'unexpected sessions beyond the first page');
      verifyIds(result.samples, page.sessions);
    }
    await check();
    const first = result.samples.find(s => s.status === 201);
    if (first) {
      const retry = await request(externalSessionRequest({ id: first.id, projectRoot: covenHome }));
      assert.equal(retry.statusCode, 200);
      assert.equal(JSON.parse(retry.body).id, first.id);
    }
    stopDaemon(options);
    socket = await startDaemon(options);
    await check();
    assert.equal(result.successes, result.count);
    passed = true;
  } finally {
    // Startup can fail after spawning but before returning a socket.
    try {
      stopDaemon(options);
    } catch (error) {
      console.error(`Could not stop trial daemon at ${covenHome}`, error);
      if (passed) throw error;
    }
    if (passed) await rm(covenHome, { recursive: true, force: true });
    else console.error(`Trial failed. Preserved disposable home at ${covenHome}`);
  }
}

if (isMainModule(import.meta.url)) {
  const [, , binary, levels = '32'] = process.argv;
  assert.ok(binary, 'usage: node scripts/benchmark-registration.mjs BINARY [1,2,4,8,16,32,64]');
  for (const clients of levels.split(',').map(Number)) {
    await trial(resolve(binary), clients);
  }
}
