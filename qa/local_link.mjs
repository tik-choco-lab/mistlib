// Browsers without WebRTC must reach each other through the native node on
// each machine: browser - local link - native - ICE+QUIC - native - local link - browser.
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { mkdir, stat as fileStat, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { dirname, resolve } from 'node:path';
import { parseArgs } from 'node:util';
import { setTimeout as delay } from 'node:timers/promises';
import { browserClient, nativeClient, until } from './clients.mjs';
import { hostPackage } from './host.mjs';
import { startRelay } from './relay.mjs';

const { values: args } = parseArgs({ options: Object.fromEntries(
  ['native', 'package', 'browser', 'out'].map(key => [key, { type: 'string' }])) });
for (const key of ['native', 'package', 'browser', 'out']) assert(args[key], `--${key} is required`);
const output = resolve(args.out), logs = output.replace(/\.json$/, '') + '-logs';
await mkdir(logs, { recursive: true });
await mkdir(dirname(output), { recursive: true });

const WAIT_MS = 60000;
const STORAGE_BYTES = 1024 * 1024;
const report = { browser: args.browser, startedAt: new Date().toISOString(), cases: [], passed: false };
const resources = new Set();
const text = event => Buffer.from(event.data).toString();

function removeWebRtc() {
  for (const name of ['RTCPeerConnection', 'webkitRTCPeerConnection', 'RTCDataChannel']) delete window[name];
}

async function phase(id, action) {
  const result = { id, passed: false }, started = performance.now();
  report.cases.push(result);
  try { result.metrics = await action() ?? {}; result.passed = true; }
  finally {
    result.durationMs = Math.round(performance.now() - started);
    console.log(`${id}: ${result.passed ? 'PASS' : 'FAIL'} ${JSON.stringify(result.metrics ?? {})}`);
  }
}

async function freePort() {
  const server = createServer();
  await new Promise(done => server.listen(0, '127.0.0.1', done));
  const { port } = server.address();
  await new Promise(done => server.close(done));
  return port;
}

const own = client => { resources.add(client); return client; };
const kill = async client => { resources.delete(client); await client.close(); };
const stats = client => client.command({ op: 'stats' });
const localLinks = async client => ((await stats(client)).localLinks ?? []).map(link => link.id);
const viaOf = async (client, peer) =>
  (await stats(client)).peerRelay.relayedPeers.find(entry => entry.id === peer.node)?.via;
const peerEvents = async (client, peer) => (await client.events())
  .filter(event => ['connected', 'disconnected'].includes(event.kind) && event.sender === peer.node)
  .map(event => event.kind);
const waitEvents = async (client, peer, expected) => {
  const events = await until(() => peerEvents(client, peer), got => got.length >= expected.length, WAIT_MS,
    `${client.name} sees ${expected.join(',')} for ${peer.node}`);
  assert.deepEqual(events, expected, `${client.name} events for ${peer.node}`);
};
const received = async (client, prefix) => (await client.events())
  .filter(event => event.kind === 'raw' && text(event).startsWith(prefix))
  .map(event => Number(text(event).slice(prefix.length)));

// Every message exactly once and in order, both ways.
async function exchange(room, a, z, label, count) {
  const pairs = [[a, z], [z, a]], expected = Array.from({ length: count }, (_, index) => index);
  for (const index of expected) {
    await Promise.all(pairs.map(([from, to]) => from.command({ op: 'send', room, target: to.node,
      data: Array.from(Buffer.from(`${label}:${index}`)) })));
  }
  for (const [, to] of pairs) {
    await until(() => received(to, `${label}:`), got => got.length >= count, WAIT_MS, `${to.name} received ${label}`);
  }
  await delay(500); // late duplicates
  for (const [, to] of pairs) assert.deepEqual(await received(to, `${label}:`), expected, `${to.name}: ${label}`);
}

async function transfer(from, to, seed) {
  const stored = await from.command({ op: 'store-generated', seed, size: STORAGE_BYTES }, 120000);
  const started = performance.now();
  const fetched = await to.command({ op: 'get-digest', cid: stored.cid }, 120000);
  assert.deepEqual(fetched, { sha256: stored.sha256, size: stored.size }, 'storage digest');
  return Math.round(performance.now() - started);
}

const host = own(await hostPackage(args.package, { unpacked: (await fileStat(args.package)).isDirectory() }));
const browserType = (await import('playwright'))[args.browser];

// `positions`: whether the pages report a position. Apps without a space, such
// as a chat, never do, so nothing but the signaling asks for the connection.
async function scenario(label, { positions }) {
  const nonce = randomUUID(), room = `local-link-qa-${nonce}`;
  const nostr = own(await startRelay());
  const ports = { a: await freePort(), z: await freePort() };
  const base = { iceServers: [], aoiRange: 100,
    signaling: { mode: 'nostr', nostr: { relays: [nostr.url], inviteSalt: 'local-link-qa', inviteCode: nonce } } };

  // The native nodes are never told the room: serving the browser is their only reason to join it.
  const native = async (side, id, localLink = {}) => {
    const client = own(await nativeClient(resolve(args.native), logs, `${label}-${id}`));
    client.node = `${id}-${nonce}`;
    await client.info();
    await client.command({ op: 'init', node: client.node, config: { ...base, peerRelay: { serve: true },
      localLink: { listen: `127.0.0.1:${ports[side]}`, allowedOrigins: [host.url], joinRooms: true, ...localLink } } });
    return client;
  };
  const browser = async (side, name = side) => {
    const client = own(await browserClient(browserType, host.url, logs, `${label}-browser-${name}`,
      { trace: false, initScript: removeWebRtc }));
    client.node = `browser-${side}-${nonce}`;
    assert.equal(await client.page.evaluate(() => typeof RTCPeerConnection), 'undefined');
    await client.command({ op: 'init', node: client.node, config: { ...base,
      localLink: { connect: `ws://127.0.0.1:${ports[side]}` } } });
    await client.command({ op: 'join', room });
    if (positions) await client.command({ op: 'position', room, position: [1, 0, 0] });
    return client;
  };

  let a, z, nativeA, nativeZ;
  if (positions) await phase(`${label}/origin-is-refused`, async () => {
    const strict = await native('a', 'native-strict', { allowedOrigins: ['https://other.example'] });
    a = await browser('a', 'refused');
    await delay(5000);
    assert.deepEqual(await localLinks(a), []);
    assert.deepEqual(await localLinks(strict), []);
    await kill(a); await kill(strict);
  });
  await phase(`${label}/connects-without-webrtc`, async () => {
    nativeA = await native('a', 'native-a'); nativeZ = await native('z', 'native-z');
    const started = performance.now();
    a = await browser('a'); z = await browser('z');
    await Promise.all([waitEvents(a, nativeA, ['connected']), waitEvents(z, nativeZ, ['connected'])]);
    await Promise.all([waitEvents(a, z, ['connected']), waitEvents(z, a, ['connected'])]);
    const connectionMs = Math.round(performance.now() - started);
    // Each browser has exactly its own native node as a direct link.
    assert.deepEqual(await localLinks(a), [nativeA.node]);
    assert.deepEqual(await localLinks(z), [nativeZ.node]);
    assert.equal(await viaOf(a, z), nativeA.node);
    assert.equal(await viaOf(z, a), nativeZ.node);
    const routes = async (client, peer) => (await stats(client)).peerRoutes.filter(row => row.id === peer.node)
      .map(({ state, path, via }) => ({ state, path, via }));
    for (const [client, own, peer] of [[a, nativeA, z], [z, nativeZ, a]]) {
      assert.deepEqual(await routes(client, own), [{ state: 'connected', path: 'localLink', via: undefined }]);
      assert.deepEqual(await routes(client, peer), [{ state: 'connected', path: 'peerRelay', via: own.node }]);
      assert.deepEqual(await routes(own, client), [{ state: 'connected', path: 'localLink', via: undefined }]);
    }
    assert.deepEqual(await routes(nativeA, nativeZ), [{ state: 'connected', path: 'iceQuic', via: undefined }]);
    const link = (await stats(nativeA)).nodes.find(node => node.id === nativeZ.node)?.link;
    assert.equal(link, 'iceQuic', 'the native nodes must be linked by ICE+QUIC');
    return { connectionMs };
  });
  await phase(`${label}/messages-and-storage`, async () => {
    await exchange(room, a, z, 'first', 200);
    const storageMs = [await transfer(a, z, 0x10ca1001), await transfer(z, a, 0x10ca1002)];
    for (const relay of [nativeA, nativeZ]) {
      assert((await stats(relay)).peerRelay.forwardedBytes > STORAGE_BYTES, `${relay.name} forwarded the data`);
      assert.equal((await relay.events()).filter(event => event.kind === 'raw').length, 0,
        'a relay must not be handed the data of the pair');
    }
    return { storageMs };
  });
  const expected = ['connected', 'disconnected', 'connected'];
  await phase(`${label}/native-restart`, async () => {
    await kill(nativeZ); // SIGKILL
    await Promise.all([waitEvents(a, z, expected.slice(0, 2)), waitEvents(z, a, expected.slice(0, 2))]);
    const started = performance.now();
    nativeZ = await native('z', 'native-z2');
    await waitEvents(z, nativeZ, ['connected']);
    await Promise.all([waitEvents(a, z, expected), waitEvents(z, a, expected)]);
    const recoveryMs = Math.round(performance.now() - started);
    await exchange(room, a, z, 'recovered', 50);
    return { recoveryMs };
  });
  // A reloaded page keeps its id; this time the smaller id joins last.
  if (!positions) await phase(`${label}/page-restart`, async () => {
    await kill(a);
    const started = performance.now();
    a = await browser('a', 'a2');
    await waitEvents(a, z, ['connected']);
    const reconnectMs = Math.round(performance.now() - started);
    await exchange(room, a, z, 'reloaded', 50);
    return { reconnectMs };
  });
}

try {
  // Independent rooms, relays and processes; together to save time.
  const results = await Promise.allSettled([
    scenario('positions', { positions: true }), scenario('no-positions', { positions: false })]);
  const errors = results.filter(result => result.status === 'rejected').map(result => result.reason);
  if (errors.length) throw new Error(errors.map(error => error.stack || error).join('\n'));
  report.passed = true;
} catch (error) {
  report.error = String(error.stack || error);
  process.exitCode = 1;
} finally {
  for (const resource of [...resources].reverse()) await resource.close().catch(() => {});
  report.finishedAt = new Date().toISOString();
  await writeFile(output, JSON.stringify(report, null, 2) + '\n');
  console.log(JSON.stringify({ passed: report.passed, cases: report.cases.length, error: report.error }));
}
