// Optional local load test of the native ABI. The fixture only provides
// signaling. Each participant has its own process and real P2P transports.
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { mkdir, writeFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { isDeepStrictEqual, parseArgs } from 'node:util';
import { nativeClient, until } from './clients.mjs';
import { startRelay } from './relay.mjs';

const { values: args } = parseArgs({ options: {
  ...Object.fromEntries(['native', 'out', 'nodes', 'dimensions', 'seed', 'seconds', 'max-connections']
    .map(key => [key, { type: 'string' }])),
  webrtc: { type: 'boolean' }, move: { type: 'boolean' },
} });
assert(args.native, '--native is required');
const population = Number(args.nodes ?? (args.move ? 50 : 12)), dimensions = Number(args.dimensions ?? 7);
const seconds = Number(args.seconds ?? (args.move ? 90 : 60)), seed = Number(args.seed ?? 42);
const maxConnectionCount = Number(args['max-connections'] ?? 30);
assert(Number.isInteger(population) && population >= 10 && population <= 128);
assert(Number.isInteger(dimensions) && dimensions > 0 && dimensions <= 16324);
assert(Number.isInteger(seconds) && seconds > 0);
assert(Number.isSafeInteger(seed));
assert(Number.isSafeInteger(maxConnectionCount) && maxConnectionCount > 0);
if (args.move) assert(population >= 20 && seconds >= 9 && seconds % 3 === 0,
  '--move requires >=20 participants and three equal observation windows');
const binary = resolve(args.native), room = 'convergence';
const output = resolve(args.out ?? 'qa/results/nd-convergence.json');
const logs = output.replace(/\.json$/, '') + '-logs';
await mkdir(logs, { recursive: true });
let state = seed;
const axis = () => {
  state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
  return ((state >>> 16) - 32768) / 65536;
};
const peers = Array.from({ length: population }, (_, i) => {
  const base = Array.from({ length: dimensions }, axis);
  // Two groups separated only on the final axis. At each transition half
  // the members switch groups, so some true neighbors are entirely new.
  const shifted = args.move ? base.slice() : base;
  if (args.move) shifted[dimensions - 1] += Math.ceil(Math.sqrt(dimensions)) + 2;
  const initial = i & 1 ? shifted : base;
  const moved = i & 2 ? shifted : base;
  return { node: 'peer-' + String(i).padStart(3, '0'), initial, moved, position: initial,
    truth: new Set(), added: new Set(), visible: new Map(), seen: new Set(), links: 0,
    last: -Infinity, connects: 0, disconnects: 0 };
});
const index = new Map(peers.map(p => [p.node, p]));
const distance = (a, b) => Math.hypot(...a.map((x, j) => x - b[j]));
const pairs = () => peers.flatMap((a, i) => peers.slice(i + 1).map(b => ({
  a, b, d: distance(a.position, b.position),
}))).sort((a, b) => a.d - b.d);
const initialPairs = pairs();
const k = 4 * population;
const aoiRange = Math.fround((initialPairs[k - 1].d + initialPairs[k].d) / 2);
let expected = 0, phase = 0, added = 0;
function updateTruth(sorted) {
  expected = 0; added = 0;
  for (const p of peers) { p.previous = p.truth; p.truth = new Set(); p.added.clear(); }
  for (const { a, b, d } of sorted) {
    if (d > aoiRange) break;
    a.truth.add(b.node); b.truth.add(a.node); expected += 2;
    if (phase && !a.previous.has(b.node)) {
      a.added.add(b.node); b.added.add(a.node); added += 2;
    }
  }
}
updateTruth(initialPairs);
const report = { seed, population, dimensions, seconds, aoiRange, expected,
  moves: [],
  maxConnectionCount, maxTrueNeighbors: Math.max(...peers.map(p => p.truth.size)),
  overCapacity: peers.filter(p => p.truth.size > maxConnectionCount).length,
  webRtcOnly: !!args.webrtc, samples: [], passed: false };
const relay = await startRelay();
const config = {
  iceServers: [], maxConnectionCount, ...(args.webrtc ? { webrtcIceQuic: false } : {}),
  ndRooms: { [room]: { dimensions, aoiRange } },
  signaling: { mode: 'nostr', nostr: { relays: [relay.url], inviteCode: randomUUID(), inviteSalt: 'nd' } },
};
const all = fn => Promise.all(peers.map(fn));
const data = event => JSON.parse(Buffer.from(event.data).toString());
// serde_json writes the shortest decimal that round-trips as f32. JS parses
// it as a double. Compare every coordinate at the ABI's actual precision.
function verify(p, id, coordinates, inAoi) {
  const peer = index.get(id);
  assert(peer && peer !== p);
  const actual = coordinates.map(Math.fround);
  // A queued observation may contain a previous valid coordinate during a
  // transition. Never accept a coordinate the sender has not submitted.
  const sent = phase && isDeepStrictEqual(actual, peer.moved) ? peer.moved : peer.initial;
  assert.deepEqual(actual, sent);
  if (inAoi) {
    const possible = phase ? [p.initial, p.moved].some(x => distance(x, sent) <= aoiRange) : p.truth.has(id);
    assert(possible, `unexpected neighbor ${id} for ${p.node}`);
  }
  return sent;
}
async function collect(p, now) {
  for (const event of await p.client.drain()) {
    assert.equal(event.room, room);
    assert(!['1', '7', 'raw'].includes(event.kind), 'internal or XYZ event in ND room');
    if (event.kind === 'connected') p.connects++;
    if (event.kind === 'disconnected') p.disconnects++;
    if (event.kind === '4') {
      const neighbors = data(event);
      p.links = neighbors.length;
      assert.equal(new Set(neighbors.map(n => n.id)).size, p.links);
      for (const { id, coordinates } of neighbors) {
        assert(index.has(id) && id !== p.node);
        if (coordinates !== null) verify(p, id, coordinates, false);
      }
    }
    if (event.kind === '13') {
      verify(p, event.sender, data(event).coordinates, true);
    }
    if (event.kind !== 'aoi') continue;
    const nodes = data(event);
    p.visible.clear();
    for (const { id, coordinates } of nodes) {
      p.visible.set(id, verify(p, id, coordinates, true));
      p.seen.add(id);
    }
    assert.equal(p.visible.size, nodes.length);
    p.last = now;
  }
}
try {
  // Complete process creation before timing the simultaneous join.
  for (const p of peers) {
    p.client = await nativeClient(binary, logs, p.node, { logEvents: false });
    const build = await p.client.info();
    report.build ??= build;
    assert.deepEqual(build, report.build);
    await p.client.command({ op: 'init', node: p.node, config });
  }
  const start = performance.now();
  await all(async p => {
    await p.client.command({ op: 'join', room });
    await until(() => p.client.events(), events => events.some(e => e.kind === '10'), 30000, 'join');
    assert(await p.client.command({ op: 'position-nd', room, position: p.position }));
  });
  report.allUpdatedMs = Math.round(performance.now() - start);
  for (let second = 1; second <= seconds; second++) {
    await delay(Math.max(0, start + second * 1000 - performance.now()));
    const ms = Math.round(performance.now() - start);
    await all(p => collect(p, ms));
    const fresh = peers.filter(p => ms - p.last < 2500);
    const observed = fresh.reduce((sum, p) => sum + p.visible.size, 0);
    // Count directed misses with either endpoint at its connection target.
    // This is a correlation at sample time, not proof of causation.
    let missesNearLimit = 0, hits = 0, addedHits = 0;
    for (const p of fresh) for (const node of p.truth) {
      const peer = index.get(node);
      if (p.visible.get(node) === peer.position) {
        hits++;
        if (p.added.has(node)) addedHits++;
      } else if (Math.max(p.links, peer.links) >= maxConnectionCount - 1) {
        missesNearLimit++;
      }
    }
    const row = { second, ms, phase, fresh: fresh.length, expected, observed, hits, added, addedHits,
      missesNearLimit,
      seen: peers.reduce((sum, p) => sum + p.seen.size, 0),
      links: fresh.reduce((sum, p) => sum + p.links, 0),
      connects: peers.reduce((sum, p) => sum + p.connects, 0),
      disconnects: peers.reduce((sum, p) => sum + p.disconnects, 0),
      maxLinks: Math.max(0, ...fresh.map(p => p.links)),
      isolated: fresh.filter(p => p.links === 0).length };
    report.samples.push(row);
    if (second % 5 === 0 || second === seconds) console.log(second, hits, '/', expected, row);
    if (args.move && (second === seconds / 3 || second === 2 * seconds / 3)) {
      phase++;
      const moving = peers.filter(p => p.initial !== p.moved);
      const issuedMs = Math.round(performance.now() - start);
      await Promise.all(moving.map(async p => {
        p.position = phase === 1 ? p.moved : p.initial;
        assert(await p.client.command({ op: 'position-nd', room, position: p.position }));
      }));
      const acceptedMs = Math.round(performance.now() - start);
      updateTruth(pairs());
      report.moves.push({ phase, issuedMs, acceptedMs, moved: moving.length, expected, added });
    }
  }
  const diagnostics = await all(p => p.client.command({ op: 'stats' }));
  // On Linux memoryMb is /proc/self/status VmRSS / 1024. The host process
  // includes Python and shared libraries. Do not sum this as private memory.
  const rss = diagnostics.map(s => s.memoryMb).sort((a, b) => a - b);
  if (rss.every(v => Number.isFinite(v) && v > 0)) {
    report.rssMiBAtLastStats = {
      p50: rss[Math.ceil(population * 0.50) - 1],
      p95: rss[Math.ceil(population * 0.95) - 1],
      max: rss.at(-1),
    };
  }
  const links = { iceQuic: 0, webrtc: 0 };
  for (const stats of diagnostics) {
    assert.deepEqual(stats.protocol.incompatiblePeers, []);
    for (const node of stats.nodes ?? []) {
      if (node.connectionState !== 'connected') continue;
      assert(Object.hasOwn(links, node.link));
      links[node.link]++;
    }
  }
  report.connectedAtLastStats = links;
  if (args.webrtc) assert.equal(links.iceQuic, 0);
  assert(report.samples.some(s => s.fresh === population), 'no complete snapshot');
  assert(report.samples.some(s => s.hits > 0), 'no neighbors observed');
  for (const move of report.moves) {
    assert(report.samples.some(s => s.phase === move.phase && s.addedHits > 0), 'no new neighbor after move');
  }
  report.relay = { ...relay.counts };
  report.passed = true;
} catch (error) {
  report.error = String(error.stack || error);
  throw error;
} finally {
  const closed = await Promise.allSettled(peers.map(p => p.client?.close()));
  await relay.close();
  if (closed.some(result => result.status !== 'fulfilled')) report.passed = false;
  await writeFile(output, JSON.stringify(report, null, 2) + '\n');
  if (!report.error) assert(report.passed, 'failed to close participant');
}
