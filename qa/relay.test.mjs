import test from 'node:test';
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { WebSocket } from 'ws';
import { startRelay } from './relay.mjs';
import { until, bounded } from './clients.mjs';

test('a hung consumer API fails within its deadline; real errors stay failures', async () => {
  await assert.rejects(bounded(new Promise(() => {}), 20, 'hung join'), /deadline exceeded: hung join/);
  const failure = new Error('actual consumer failure');
  await assert.rejects(bounded(Promise.reject(failure), 1000, 'join'), error => error === failure);
  assert.equal(await bounded(Promise.resolve('done'), 1000, 'join'), 'done');
});

test('relay fixture routes rooms, injects a real drop/duplicate, and closes live sockets', async () => {
  const relay = await startRelay();
  const a = new WebSocket(relay.url), b = new WebSocket(relay.url);
  try {
    await Promise.all([once(a, 'open'), once(b, 'open')]);
    const messages = [];
    b.on('message', bytes => messages.push(JSON.parse(bytes.toString())));
    b.send(JSON.stringify(['REQ', 'room-a', { kinds: [25050], '#d': ['a'] }]));
    await until(() => messages, values => values.some(v => v[0] === 'EOSE'), 1000, 'subscription ready');
    const publish = (id, room = 'a') => a.send(JSON.stringify(['EVENT', { id, kind: 25050, pubkey: 'qa', tags: [['d', room]] }]));
    publish('wrong-room', 'b');
    await until(() => relay.counts.events, n => n === 1, 1000, 'wrong-room event processed');
    relay.faults.dropNextEvent = true;
    publish('dropped');
    await until(() => relay.counts.dropped, n => n === 1, 1000, 'injected drop');
    relay.faults.duplicate = true;
    publish('twice');
    await until(() => messages, values => values.filter(v => v[0] === 'EVENT').length === 2, 1000, 'duplicate delivery');
    assert.deepEqual(messages.filter(v => v[0] === 'EVENT').map(v => v[2].id), ['twice', 'twice']);
    const closed = Promise.all([once(a, 'close'), once(b, 'close')]);
    relay.outage();
    await closed;
    assert.equal(relay.counts.disconnected, 2);
  } finally { a.terminate(); b.terminate(); await relay.close(); }
});

test('holding one pair delays or drops only that pair\'s events', async () => {
  const relay = await startRelay();
  const a = new WebSocket(`${relay.url}/a`), b = new WebSocket(`${relay.url}/b`), c = new WebSocket(`${relay.url}/c`);
  const seen = { b: [], c: [] };
  try {
    await Promise.all([a, b, c].map(socket => once(socket, 'open')));
    for (const [name, socket] of [['b', b], ['c', c]]) {
      socket.on('message', bytes => { const value = JSON.parse(bytes.toString()); if (value[0] === 'EVENT') seen[name].push(value[2].id); });
      const ready = once(socket, 'message'); // EOSE
      socket.send(JSON.stringify(['REQ', 'all', { kinds: [25050] }]));
      await ready;
    }
    const publish = async id => {
      a.send(JSON.stringify(['EVENT', { id, kind: 25050, pubkey: 'key-a', tags: [] }]));
      await until(() => seen.c, ids => ids.includes(id), 1000, `c gets ${id}`);
    };
    relay.hold('a', 'b');
    await publish('1'); await publish('2');
    assert.deepEqual(seen.b, []);
    relay.release('a', 'b');
    await until(() => seen.b, ids => ids.length === 2, 1000, 'held events released');
    relay.hold('a', 'b');
    await publish('3');
    relay.release('a', 'b', { discard: true });
    await publish('4');
    await until(() => seen.b, ids => ids.includes('4'), 1000, 'b gets events again');
    assert.deepEqual(seen.b, ['1', '2', '4']);
  } finally { a.terminate(); b.terminate(); c.terminate(); await relay.close(); }
});
