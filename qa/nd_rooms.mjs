// Standalone public-API test. From the workspace root with qa dependencies installed:
// node qa/nd_rooms.mjs --native target/debug/libmistlib.so --package mistlib-wasm/pkg
// --pair native-native needs only --native, --pair browser-browser only --package.
// --package accepts an unpacked web build or a release tarball. --browser defaults to chromium.
// --dimensions 1,3,32,97,257 exercises additional room sizes after the standard checks.
// --group adds a third client of the first kind in a separate room.
// --legacy-native path/to/libmistlib.so also checks an earlier native build.
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { mkdir, readFile, stat, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { isDeepStrictEqual, parseArgs } from 'node:util';
import { browserClient, nativeClient, until } from './clients.mjs';
import { hostPackage } from './host.mjs';
import { startRelay } from './relay.mjs';

const { values: args } = parseArgs({ options: { group: { type: 'boolean' }, ...Object.fromEntries(
  ['native', 'legacy-native', 'package', 'pair', 'browser', 'out', 'dimensions']
    .map(key => [key, { type: 'string' }])) } });
const pair = args.pair ?? 'native-browser', browserName = args.browser ?? 'chromium';
assert(/^(native|browser)-(native|browser)$/.test(pair), 'expected a native/browser pair');
const kinds = pair.split('-');
if (kinds.includes('native')) assert(args.native, '--native is required');
if (kinds.includes('browser')) assert(args.package, '--package is required');
const output = resolve(args.out ?? `qa/results/nd-${pair}.json`);
const logs = output.replace(/\.json$/, '') + '-logs';
await mkdir(logs, { recursive: true });
const policy = JSON.parse(await readFile(new URL('./policy.json', import.meta.url)));
const nonce = randomUUID(), ids = [`a-${nonce}`, `z-${nonce}`];
const profile = dimensions => ({ dimensions, aoiRange: 5, unit: 'm' });
const rooms = { room4: profile(4), room7: profile(7) };
if (args.group) rooms.group = profile(7);
if (args['legacy-native']) rooms['old-nd'] = profile(3);
const extra = args.dimensions?.split(',').map(Number) ?? [];
for (const n of new Set(extra)) {
  assert(Number.isSafeInteger(n) && n > 0, 'invalid test dimension');
  rooms[`extra-${n}`] = profile(n);
}
const conflicts = ['different', 'legacy', 'unit', 'radius'];
const clients = [], resources = [], configs = [];
const report = { pair, passed: false, buildInfo: [], cases: [] };
const both = fn => Promise.all(clients.map(fn));
const histories = new WeakMap();
async function history(client) {
  if (!histories.has(client)) histories.set(client, []);
  const events = histories.get(client);
  events.push(...await client.drain({ serialized: true }));
  return events;
}
const marks = () => both(async client => (await history(client)).length);
const json = event => JSON.parse(Buffer.from(event.data).toString('utf8'));
const point = (room, end) => {
  const n = rooms[room].dimensions;
  // JSON in the native test driver maps -0 to +0. Use nonzero fractions
  // exactly representable in f32 so the same input reaches both clients.
  return [...Array.from({ length: n - 1 }, (_, i) => i ? -(1 + i % 17) * 0.25 : n), end];
};
const wait = (i, room, start, test, label) => until(async () =>
  (await history(clients[i])).slice(start).filter(e => e.room === room), test,
policy.connectionDeadlineMs, `${clients[i].name} ${room} ${label}`);

async function phase(name, action) {
  const result = { name, passed: false }, start = performance.now();
  report.cases.push(result);
  try { await action(); result.passed = true; }
  finally {
    result.durationMs = Math.round(performance.now() - start);
    console.log(`${name} ${result.passed ? 'PASS' : 'FAIL'} (${result.durationMs} ms)`);
  }
}

async function connect(room, rejoin = false) {
  const start = await marks();
  await both((client, i) => (!rejoin || i === 1) && client.command({ op: 'join', room }));
  await both((_, i) => wait(i, room, start[i], events =>
    events.some(e => e.kind === 'connected' && e.sender === ids[1 - i]), 'connected'));
}

async function update(i, room, position, accept = true) {
  const command = clients[i].command({ op: 'position-nd', room, position });
  if (kinds[i] === 'native') assert.equal(await command, accept, `native ND update in ${room}`);
  else if (accept) await command;
  else await assert.rejects(command, error =>
    !/RuntimeError|unreachable|deadline exceeded|unsupported by|closed|browser errors/i.test(String(error)));
}

// The first coordinates match within each room. Only the final axis changes.
// A snapshot from before the command must not satisfy a transition.
async function move(room, ends, changed = [0, 1], transition) {
  const start = await marks();
  const points = ends.map(end => point(room, end));
  const inside = Math.abs(ends[0] - ends[1]) <= rooms[room].aoiRange;
  await Promise.all(changed.map(i => update(i, room, points[i])));
  await both((_, i) => wait(i, room, start[i], events => {
    const peer = 1 - i, expected = { id: ids[peer], coordinates: points[peer] };
    if (transition && !events.some(e => e.kind === transition && e.sender === expected.id)) return false;
    if (inside && changed.includes(peer) && !events.some(e => e.kind === '13' &&
      e.sender === expected.id && isDeepStrictEqual(json(e), { coordinates: expected.coordinates }))) return false;
    const aoi = events.findLast(e => e.kind === 'aoi');
    if (!aoi || !isDeepStrictEqual(json(aoi), inside ? [expected] : [])) return false;
    const neighbors = events.findLast(e => e.kind === '4');
    return !inside || (neighbors && isDeepStrictEqual(json(neighbors), [expected]));
  }, `last axes ${ends.join('/')} and AOI ${inside ? 'inside' : 'outside'}`));
}

async function checkLegacyIsolation() {
  const room = 'xyz';
  await connect(room);
  const start = await marks();
  await both(async (client, i) => {
    await update(i, room, [1, 2, 3], false);
    const wrong = client.command({ op: 'position', room: 'room4', position: [1000, 0, 0] });
    if (kinds[i] === 'native') await wrong;
    else await assert.rejects(wrong, /update_position_nd_in_room/);
    await client.command({ op: 'position-all', position: [i + 2, 3, 4] });
  });
  await both(async (client, i) => {
    const peer = 1 - i, id = ids[peer];
    await wait(i, room, start[i], events => events.some(e => e.kind === '7' && e.sender === id &&
      isDeepStrictEqual(json(e), { x: peer + 2, y: 3, z: 4 })), 'legacy XYZ event');
    for (const [ndRoom, ends] of [['room4', [1, 3]], ['room7', [21, 23]]]) {
      const expected = { id, coordinates: point(ndRoom, ends[peer]) };
      await wait(i, ndRoom, start[i], events => events.some(e => e.kind === 'aoi' &&
        isDeepStrictEqual(json(e), [expected])), 'global XYZ update left ND intact');
      if (kinds[i] !== 'browser') continue;
      assert.deepEqual(await client.command({ op: 'neighbors', room: ndRoom }), [expected]);
      const nodes = await client.command({ op: 'nodes', room: ndRoom });
      assert.deepEqual(nodes.find(n => n.id === ids[i])?.coordinates, point(ndRoom, ends[i]));
      for (const op of ['neighbors', 'nodes']) {
        const legacy = await client.command({ op });
        assert(legacy.length > 0 && legacy.every(n => 'x' in n && !('coordinates' in n)));
      }
    }
  });
}

async function checkIncompatible() {
  for (const [i, room] of conflicts.entries()) {
    // Nostr discovery is ephemeral. Alternate which endpoint starts first,
    // after its initial announcement has already left the relay.
    const first = i % 2;
    await clients[first].command({ op: 'join', room });
    await wait(first, room, 0, events => events.some(e => e.kind === '10'), 'first joined');
    await delay(150);
    await clients[1 - first].command({ op: 'join', room });
  }
  report.refusals = await both(async client => {
    const peers = await until(async () => (await client.command({ op: 'stats' })).protocol.incompatiblePeers,
      list => conflicts.every(room => list.some(p => p.roomId === room)),
      policy.connectionDeadlineMs, `${client.name} incompatible room diagnostics`);
    for (const peer of peers) {
      assert(conflicts.includes(peer.roomId), 'compatible room rejected');
      assert(peer.signalingPubkey);
      assert.match(peer.reason, /spatial profile mismatch/i);
    }
    return peers;
  });
  await delay(policy.negativeObservationMs);
  await both(async (client, i) => {
    for (const event of await history(client)) {
      const { kind, room, sender } = event;
      if (room === 'xyz') {
        assert.notEqual(kind, '13');
        continue;
      }
      assert(!['1', 'raw'].includes(kind), `internal data exposed to the app in ${room}`);
      assert.notEqual(kind, '7', 'XYZ event emitted in ND room');
      if (!Object.hasOwn(rooms, room)) {
        assert(!['connected', '5', '13'].includes(kind), `incompatible peer admitted in ${room}`);
        if (['4', 'aoi'].includes(kind)) assert.deepEqual(json(event), []);
      } else if (kind === '13') {
        assert.equal(sender, ids[1 - i]);
        assert.equal(json(event).coordinates.length, rooms[room].dimensions, 'room isolation');
      } else if (kind === '4' || kind === 'aoi') {
        for (const node of json(event)) {
          assert.equal(node.id, ids[1 - i]);
          if (kind === '4' && node.coordinates === null) continue;
          assert.equal(node.coordinates.length, rooms[room].dimensions, 'room isolation');
        }
      }
    }
  });
}

async function checkReconfiguration() {
  const room = 'room4';
  // The config applies to future joins. Existing sessions must retain their
  // original wire profile, including the room being reconfigured.
  await both(async (client, i) => {
    // The entire map must fit the new budget, even for inactive rooms. The
    // native setter has no return value, so check atomicity via get_config.
    const retained = await client.command({ op: 'configure', expectRejected: true,
      config: { ndRooms: { [room]: profile(11), tooLarge: profile(4037) }, maxMessageBytes: 16384 } });
    assert.equal(retained.ndRooms[room].dimensions, 4);
    assert.equal(retained.ndRooms.tooLarge, undefined);
    assert.equal(retained.maxMessageBytes, 65536);
    for (const n of extra) delete configs[i][`extra-${n}`];
    configs[i][room] = profile(11);
    configs[i].budget = profile(7);
    const maxMessageBytes = i ? 16384 : 65536;
    const updated = await client.command({ op: 'configure', config: { ndRooms: configs[i], maxMessageBytes } });
    assert.equal(updated.ndRooms[room].dimensions, 11);
    assert.equal(updated.maxMessageBytes, maxMessageBytes);
    await update(i, room, Array(11).fill(0), false);
  });
  await move(room, [41, 42]);
  await move('room7', [15, 16]);
  const start = await marks();
  await both(client => client.command({ op: 'join', room: 'budget' }));
  await both(async (client, i) => {
    await wait(i, 'budget', start[i], events => events.some(e => e.kind === '10'), 'joined');
    await until(async () => (await client.command({ op: 'stats' })).protocol.incompatiblePeers,
      list => list.some(p => p.roomId === 'budget' && /spatial profile mismatch/i.test(p.reason)),
      policy.connectionDeadlineMs, 'refuse different frame budget');
    const updated = await client.command({ op: 'configure', config: { maxMessageBytes: 65536 } });
    assert.equal(updated.maxMessageBytes, 65536);
  });
  await delay(policy.negativeObservationMs);
  await both(async (client, i) => {
    assert(!(await history(client)).some(e => e.room === 'budget' &&
      ['connected', 'raw', '1', '5', '7', '13'].includes(e.kind)));
    for (const name of ['budget', room]) {
      await client.command({ op: 'leave', room: name });
      await wait(i, name, start[i], events => events.some(e => e.kind === '12'), 'left');
    }
  });
  rooms[room] = profile(11);
  await connect(room);
  await both((_, i) => update(i, room, [1, 2, 3, 4], false));
  await move(room, [8, 10]);
  await move('room7', [5, 6]);
}

async function checkGroup() {
  const room = 'group';
  for (const [i, client] of clients.entries()) {
    await client.command({ op: 'join', room });
    await wait(i, room, 0, events => events.some(e => e.kind === '10'), 'group joined');
  }
  const last = [0, 4, 8];
  for (const end of [8, 1]) {
    const start = await marks();
    last[2] = end;
    await both((_, i) => update(i, room, point(room, last[i])));
    await both((_, i) => wait(i, room, start[i], events => {
      const aoi = events.findLast(e => e.kind === 'aoi');
      const expected = ids.flatMap((id, j) => i === j || Math.abs(last[i] - last[j]) > 5
        ? [] : [{ id, coordinates: point(room, last[j]) }]);
      const byId = (a, b) => a.id.localeCompare(b.id);
      return aoi && isDeepStrictEqual(json(aoi).sort(byId), expected.sort(byId));
    }, `three peers at ${last}`));
  }
  // The new peer is known only in this last room. An unscoped unicast
  // must not fall back to the first joined room or to a stale XYZ store.
  const start = await marks();
  const data = [0, 80, 255, 31];
  await clients[0].command({ op: 'send-auto', target: ids[2], data });
  await wait(2, room, start[2], events => events.some(e => e.kind === 'raw' &&
    e.sender === ids[0] && isDeepStrictEqual(e.data, data)), 'roomless unicast');
  await both(client => client.command({ op: 'leave', room }));
}

async function checkPrior(signaling) {
  const name = 'prior', prior = await nativeClient(resolve(args['legacy-native']), logs, name);
  resources.push(prior);
  report.buildInfo.push({ name, ...await prior.info() });
  const pair = [clients[0], prior], nodes = [ids[0], `prior-${nonce}`];
  await prior.command({ op: 'init', node: nodes[1], config: { iceServers: [], signaling } });
  const inRoom = (client, room, check) => until(async () =>
    (await history(client)).filter(e => e.room === room), check, policy.connectionDeadlineMs,
    `${client.name} pre-ND compatibility in ${room}`);
  const xyz = 'old-xyz';
  await Promise.all(pair.map(client => client.command({ op: 'join', room: xyz })));
  await Promise.all(pair.map((client, i) => inRoom(client, xyz, events =>
    events.some(e => e.kind === 'connected' && e.sender === nodes[1 - i]))));
  await Promise.all(pair.map((client, i) => client.command({
    op: 'position', room: xyz, position: [i + 5, 2, 3],
  })));
  await Promise.all(pair.map((client, i) => inRoom(client, xyz, events =>
    events.some(e => e.kind === '7' && e.sender === nodes[1 - i] &&
      isDeepStrictEqual(json(e), { x: 6 - i, y: 2, z: 3 })))));
  const room = 'old-nd';
  await pair[0].command({ op: 'join', room });
  await inRoom(pair[0], room, events => events.some(e => e.kind === '10'));
  await prior.command({ op: 'join', room });
  await inRoom(prior, room, events => events.some(e => e.kind === '10'));
  await until(async () => (await pair[0].command({ op: 'stats' })).protocol.incompatiblePeers,
    peers => peers.some(p => p.roomId === room && /spatial profile mismatch/i.test(p.reason)),
    policy.connectionDeadlineMs, 'refuse pre-ND peer');
  await delay(policy.negativeObservationMs);
  for (const client of pair) {
    for (const event of await history(client)) {
      if (event.room === xyz) assert.notEqual(event.kind, '13');
      if (event.room === room) assert(!['connected', 'raw', '1', '5', '7', '13'].includes(event.kind));
    }
    for (const id of [room, xyz]) await client.command({ op: 'leave', room: id });
  }
}

try {
  const relay = await startRelay();
  resources.push(relay);
  const signaling = { mode: 'nostr', nostr: { relays: [relay.url], inviteSalt: 'nd-qa', inviteCode: nonce } };
  let host, browser;
  if (kinds.includes('browser')) {
    browser = (await import('playwright'))[browserName];
    assert(browser?.launchServer, `unsupported browser ${browserName}`);
    host = await hostPackage(args.package, { unpacked: (await stat(args.package)).isDirectory() });
    resources.push(host);
  }
  async function createClient(i, kind) {
    const name = `${kind}-${i}`;
    const client = kind === 'native' ? await nativeClient(resolve(args.native), logs, name)
      : await browserClient(browser, host.url, logs, name, { trace: false });
    resources.push(client);
    clients.push(client);
    report.buildInfo.push({ name, browser: client.browserVersion, ...await client.info() });
    // The second endpoint uses ordinary 3D in the conflict named "legacy".
    const ndRooms = { ...rooms, different: profile(i ? 7 : 4), ...(i ? {} : { legacy: profile(3) }),
      unit: { ...profile(4), unit: i ? 'cm' : 'm' }, radius: { ...profile(7), aoiRange: i ? 6 : 5 } };
    configs[i] = ndRooms;
    await client.command({ op: 'init', node: ids[i], config: { iceServers: [], ndRooms, signaling } });
  }
  for (const [i, kind] of kinds.entries()) await createClient(i, kind);
  await phase('two rooms', async () => {
    await connect('room4');
    await move('room4', [1, 3]);
    await connect('room7');
    await move('room7', [21, 23]);
  });
  await phase('invalid coordinates', async () => {
    for (const p of [[], [1, 2, 3], [1, 2, 3, 4, 5], [0, 0, 0, 'NaN'], [0, 0, 0, 'Infinity']]) {
      await both((_, i) => update(i, 'room4', p, false));
    }
  });
  await phase('concurrent legacy XYZ and two ND rooms', checkLegacyIsolation);
  await phase('last-axis AOI transitions', async () => {
    await move('room4', [1, 12], [1], '6');
    await move('room4', [1, 4], [1], '5');
    await move('room7', [36, 23], [0], '6');
    await move('room7', [22, 23], [0], '5');
  });
  await phase('leave and rejoin', async () => {
    const start = await marks();
    await clients[1].command({ op: 'leave', room: 'room4' });
    await wait(0, 'room4', start[0], events =>
      events.some(e => e.kind === 'disconnected' && e.sender === ids[1]), 'leave');
    await update(1, 'room4', point('room4', 2), false);
    await move('room7', [25, 27]);
    await connect('room4', true);
    await move('room4', [31, 34]);
  });
  await phase('different dimensions, legacy 3D, units and radii', checkIncompatible);
  await phase('application data in an ND room', async () => {
    const room = 'room7', start = await marks();
    await both((client, i) => client.command({ op: 'send', room, target: ids[1 - i], data: [17, 0, 255, i] }));
    await both((_, i) => wait(i, room, start[i], events => events.some(e => e.kind === 'raw' &&
      e.sender === ids[1 - i] && isDeepStrictEqual(e.data, [17, 0, 255, 1 - i])), 'app delivery'));
  });
  for (const n of new Set(extra)) {
    const room = `extra-${n}`;
    await phase(`runtime dimension ${n}`, async () => {
      await connect(room);
      await move(room, [0.25, -4.75]);
      await move(room, [0.25, -5.0], [1], '6');
      await both(client => client.command({ op: 'leave', room }));
    });
  }
  await phase('frame budget mismatch and changing dimensions on rejoin', checkReconfiguration);
  if (args.group) {
    await phase('three peers and roomless routing', async () => {
      ids.push(`m-${nonce}`);
      kinds.push(kinds[0]);
      await createClient(2, kinds[2]);
      await checkGroup();
    });
  }
  if (args['legacy-native']) await phase('pre-ND native compatibility', () => checkPrior(signaling));
  report.passed = true;
} catch (error) {
  report.error = String(error.stack || error);
  throw error;
} finally {
  for (const resource of resources.reverse()) await resource.close();
  await writeFile(output, JSON.stringify(report, null, 2) + '\n');
}
