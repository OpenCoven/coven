import assert from 'node:assert/strict';
import test from 'node:test';
import { verifyExchange } from './packaged-recovery.mjs';

const id = 'sample';
const rows = [
  ['output', 'fixture ready\r\n'],
  ['input', 'turn 1\n'],
  ['output', 'turn 1\r\nreply '],
  ['output', '1 done\r\n'],
  ['input', 'turn 2\n'],
  ['output', 'reply 2 done\n'],
  ['kill', null],
  ['exit', null]
].map(([kind, data], seq) => ({
  seq, session_id: id, kind,
  payload_json: JSON.stringify(data === null ? { status: kind === 'kill' ? 'killed' : 'failed' } : { data })
}));

test('accepts split output and ignores PTY input echo', () => {
  verifyExchange(id, rows, 2, 'linux');
});

test('ConPTY turns preserve the exact Enter key in durable input', () => {
  const conpty = rows.map(event => event.kind === 'input'
    ? { ...event, payload_json: JSON.stringify({ data: JSON.parse(event.payload_json).data.replace('\n', '\r') }) }
    : event);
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
