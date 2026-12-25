// SPEC-26: two browsers that cannot connect directly must reach each other
// through native nodes with `peerRelay.serve`, using the unchanged public API.
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { mkdir, stat, writeFile } from 'node:fs/promises';
import { dirname, resolve } from 'node:path';
import { isDeepStrictEqual, parseArgs } from 'node:util';
import { setTimeout as delay } from 'node:timers/promises';
import { browserClient, nativeClient, until } from './clients.mjs';
import { hostPackage } from './host.mjs';
import { startRelay } from './relay.mjs';

const { values: args } = parseArgs({ options: { nd: { type: 'boolean' }, ...Object.fromEntries(
  ['native', 'package', 'browser', 'out'].map(key => [key, { type: 'string' }])) } });
for (const key of ['native', 'package', 'browser', 'out']) assert(args[key], `--${key} is required`);
const output = resolve(args.out), logs = output.replace(/\.json$/, '') + '-logs';
await mkdir(dirname(output), { recursive: true });
await mkdir(logs, { recursive: true });

const CONNECT_MS = 60000;
// Defaults of peerRelay.maxBytesPerSecondPerPeer and its burst allowance.
const RATE = 1000000, BURST = 250000;
const STORAGE_BYTES = 4 * 1024 * 1024;

// Browsers publish only mDNS host candidates and native nodes publish addresses,
// so ignoring remote `.local` candidates blocks exactly the browser pair.
function blockBrowserPeers() {
  window.qaBlockDirect = true;
  const Base = window.RTCPeerConnection;
  const local = line => /^(a=)?candidate:.*\.local /.test(line);
  window.RTCPeerConnection = class extends Base {
    addIceCandidate(candidate, ...rest) {
      if (window.qaBlockDirect && local(candidate?.candidate || '')) return Promise.resolve();
      return super.addIceCandidate(candidate, ...rest);
    }
    setRemoteDescription(description, ...rest) {
      if (window.qaBlockDirect && description?.sdp) {
        description = { type: description.type,
          sdp: description.sdp.split('\r\n').filter(line => !local(line)).join('\r\n') };
      }
      return super.setRemoteDescription(description, ...rest);
    }
  };
}

const nonce = randomUUID();
const report = { browser: args.browser, startedAt: new Date().toISOString(), cases: [], passed: false };
const resources = new Set();
const text = event => Buffer.from(event.data).toString();

async function phase(name, action) {
  const result = { id: name, passed: false };
  report.cases.push(result);
  const started = performance.now();
  try { result.metrics = await action() ?? {}; result.passed = true; }
  catch (error) { result.error = String(error.stack || error); throw error; }
  finally {
    result.durationMs = Math.round(performance.now() - started);
    console.log(`${name}: ${result.passed ? 'PASS' : 'FAIL'} ${JSON.stringify(result.metrics ?? {})}`);
  }
}

const host = await hostPackage(args.package, { unpacked: args.nd && (await stat(args.package)).isDirectory() });
resources.add(host);
const browserType = (await import('playwright'))[args.browser];

async function scenario(label, action) {
  const nostr = await startRelay();
  resources.add(nostr);
  const room = `relay-qa-${nonce}-${label}`, opened = [];
  const make = async (kind, id, peerRelay) => {
    const name = `${label}-${id}`, node = `${id}-${nonce}`;
    const client = kind === 'native' ? await nativeClient(resolve(args.native), logs, name)
      : await browserClient(browserType, host.url, logs, name, { trace: false, initScript: blockBrowserPeers });
    Object.assign(client, { node });
    resources.add(client); opened.push(client);
    await client.info();
    const spatial = args.nd ? { ndRooms: { [room]: { dimensions: 7, aoiRange: 5 } } } : { aoiRange: 100 };
    await client.command({ op: 'init', node, config: { iceServers: [], ...spatial, peerRelay,
      signaling: { mode: 'nostr', nostr: { relays: [nostr.url], inviteSalt: 'relay-qa', inviteCode: nonce } } } });
    await client.command({ op: 'join', room });
    if (args.nd) {
      await until(() => client.events(), events => events.some(e => e.room === room && e.kind === '10'),
        CONNECT_MS, 'joined ND relay room');
      const accepted = await client.command({ op: 'position-nd', room, position: ndPoint(opened.length) });
      if (kind === 'native') assert(accepted);
    } else {
      await client.command({ op: 'position', room, position: [opened.length, 0, 0] });
    }
    return client;
  };
  const kill = async client => { resources.delete(client); opened.splice(opened.indexOf(client), 1); await client.close(); };
  try { await action({ make, kill, room }); }
  finally {
    for (const client of [...opened]) await kill(client);
    resources.delete(nostr); await nostr.close();
  }
}

const peerEvents = async (client, peer) => (await client.events())
  .filter(event => ['connected', 'disconnected'].includes(event.kind) && event.sender === peer.node)
  .map(event => event.kind);
const waitEvents = (client, peer, expected, timeout = CONNECT_MS) => until(() => peerEvents(client, peer),
  events => events.length >= expected.length, timeout, `${client.name} sees ${expected.join(',')} for ${peer.node}`)
  .then(events => assert.deepEqual(events, expected, `${client.name} events for ${peer.node}`));
const relayStats = async client => (await client.command({ op: 'stats' })).peerRelay;
const viaOf = async (client, peer) => (await relayStats(client)).relayedPeers.find(entry => entry.id === peer.node)?.via;
// Rows of `peerRoutes` for one peer, without the room.
const routesOf = async (client, peer) => (await client.command({ op: 'stats' })).peerRoutes
  .filter(row => row.id === peer.node);
async function checkRelayed(room, client, peer, via) {
  const rows = await routesOf(client, peer);
  assert.equal(rows.length, 1, `${client.name}: one route to ${peer.node}`);
  const { directState, ...row } = rows[0];
  assert.deepEqual(row, { room, id: peer.node, state: 'connected', path: 'peerRelay', via });
  assert.notEqual(directState, 'connected');
}
async function checkDirect(room, client, peer) {
  assert.deepEqual(await routesOf(client, peer),
    [{ room, id: peer.node, state: 'connected', path: 'webrtc', directState: 'connected' }]);
}
const ndPoint = last => [1, 2, 3, 4, 5, 6, last];

// Change only axis seven and require both browsers to observe the same
// transition. The relay is also a room member, so filter snapshots by ID.
async function checkNd(room, a, z, via) {
  // Wait for the first location refresh after the circuit came up. A new
  // transport can deliver app messages before its first spatial update.
  await Promise.all([[a, z], [z, a]].map(([client, peer]) =>
    until(() => client.events(), history => {
      const nodes = history.findLast(e => e.kind === 'aoi' && e.room === room);
      return nodes && JSON.parse(text(nodes)).some(n => n.id === peer.node);
    }, CONNECT_MS, 'initial ND peer in AOI')));
  for (const last of [25, 8]) {
    const pairs = [[a, z, last], [z, a, 3]];
    const marks = await Promise.all(pairs.map(async ([client]) => (await client.events()).length));
    await z.command({ op: 'position-nd', room, position: ndPoint(last) });
    await Promise.all(pairs.map(async ([client, peer, expected], i) => {
      await until(() => client.events(), history => {
        const events = history.slice(marks[i]).filter(e => e.room === room);
        const nodes = events.findLast(e => e.kind === 'aoi');
        const neighbors = events.findLast(e => e.kind === '4');
        if (!nodes || !neighbors) return false;
        const point = event => JSON.parse(text(event)).find(n => n.id === peer.node)?.coordinates;
        if (!isDeepStrictEqual(point(neighbors), ndPoint(expected))) return false;
        return isDeepStrictEqual(point(nodes), last === 25 ? undefined : ndPoint(expected))
          && events.some(e => e.sender === peer.node && e.kind === (last === 25 ? '6' : '5'));
      }, CONNECT_MS, 'ND relay AOI transition');
      assert.equal(await viaOf(client, peer), via);
    }));
  }
}
const received = async (client, prefix) => (await client.events()).filter(event => event.kind === 'raw' &&
  text(event).startsWith(prefix)).map(event => Number(text(event).slice(prefix.length).split(':')[0]));
const send = (from, to, room, body) => from.command({ op: 'send', room, target: to.node, data: Array.from(Buffer.from(body)) });

// Sends `count` numbered messages each way while `during` runs, then requires
// every one exactly once and in order on both sides.
async function exchange(room, a, b, label, { count, intervalMs = 0, during }) {
  const prefix = `${label}:`, pairs = [[a, b], [b, a]];
  const background = during?.();
  background?.catch(() => {});
  for (let index = 0; index < count; index++) {
    await Promise.all(pairs.map(([from, to]) => send(from, to, room, `${prefix}${index}:`)));
    if (intervalMs) await delay(intervalMs);
  }
  const extra = await background;
  const expected = Array.from({ length: count }, (_, index) => index);
  for (const [, to] of pairs) {
    await until(() => received(to, prefix), got => got.length >= count, CONNECT_MS, `${to.name} received all of ${label}`)
      .catch(async error => { error.message += `: ${(await received(to, prefix)).length}/${count}`; throw error; });
  }
  await delay(500); // late duplicates
  for (const [, to] of pairs) assert.deepEqual(await received(to, prefix), expected, `${to.name}: ${label} exact and ordered`);
  return extra;
}

async function roundTrips(room, a, b) {
  const token = randomUUID();
  await a.command({ op: 'control-config', room, target: b.node, token });
  await b.command({ op: 'control-config', room, target: a.node, token });
  await a.page.evaluate(() => {
    window.qa.control.start();
    clearInterval(window.qa.control.timer);
    const c = window.qa.control;
    c.timer = setInterval(() => {
      const id = String(++c.serial);
      c.pending.set(id, performance.now());
      c.send(`mistlib-storage-control:${c.config.token}:ping:${id}`);
    }, 100);
  });
  await delay(5000);
  const { controlSamples, controlRttP50Ms, controlRttP95Ms } = await a.command({ op: 'control-stop' });
  assert(controlSamples >= 30, `only ${controlSamples} RTT samples`);
  return { samples: controlSamples, p50Ms: controlRttP50Ms, p95Ms: controlRttP95Ms };
}

async function storageTransfer(from, to, seed) {
  const stored = await from.command({ op: 'store-generated', seed, size: STORAGE_BYTES }, 120000);
  const started = performance.now();
  const fetched = await to.command({ op: 'get-digest', cid: stored.cid }, 120000);
  const ms = performance.now() - started;
  assert.deepEqual(fetched, { sha256: stored.sha256, size: stored.size }, 'storage digest');
  return { bytes: STORAGE_BYTES, ms: Math.round(ms), bytesPerSecond: Math.round(STORAGE_BYTES / ms * 1000) };
}

try {
  await scenario('opt-in', async ({ make }) => {
    await phase('serve-is-opt-in', async () => {
      const native = await make('native', 'm', {});
      const a = await make('browser', 'a', {}), z = await make('browser', 'z', {});
      for (const client of [a, z]) await waitEvents(client, native, ['connected']);
      await delay(15000); // well past fallbackDelayMs plus the glare wait
      for (const client of [a, z]) assert.deepEqual((await relayStats(client)).relayedPeers, []);
      for (const [client, peer] of [[a, z], [z, a]]) {
        assert(!(await peerEvents(client, peer)).includes('connected'), 'browser pair must not connect');
      }
      assert.equal((await relayStats(native)).servedCircuits, 0);
    });
  });

  await scenario('relay', async ({ make, kill, room }) => {
    let a, z, relays;
    const relayOf = async () => {
      const via = await viaOf(a, z);
      const used = relays.find(relay => relay.node === via);
      assert(used, `unknown relay ${via}`);
      return used;
    };
    await phase('automatic-fallback', async () => {
      relays = [await make('native', 'm1', { serve: true }), await make('native', 'm2', { serve: true })];
      a = await make('browser', 'a', {}); z = await make('browser', 'z', {});
      const started = performance.now();
      for (const client of [a, z]) for (const relay of relays) await waitEvents(client, relay, ['connected']);
      await Promise.all([waitEvents(a, z, ['connected']), waitEvents(z, a, ['connected'])]);
      const connectionMs = Math.round(performance.now() - started);
      const used = await relayOf();
      assert.equal(await viaOf(z, a), used.node, 'both ends use one circuit');
      await checkRelayed(room, a, z, used.node);
      await checkRelayed(room, z, a, used.node);
      for (const client of [a, z]) await checkDirect(room, client, used);
      await exchange(room, a, z, 'fallback', { count: 200 });
      const stats = await until(() => relayStats(used), value => value.servedCircuits === 1 && value.forwardedBytes > 0,
        10000, 'relay stats');
      // The relay is a room member, yet it must not be handed the pair's data.
      assert.equal((await used.events()).filter(event => event.kind === 'raw').length, 0);
      return { connectionMs, forwardedBytes: stats.forwardedBytes };
    });
    const relayed = {};
    if (args.nd) await phase('nd-relayed-aoi', async () => checkNd(room, a, z, (await relayOf()).node));
    await phase('relayed-performance', async () => {
      relayed.rtt = await roundTrips(room, a, z);
      relayed.storage = await storageTransfer(a, z, 0x26a50001);
      // The default per-peer rate is a hard ceiling, whatever the path can do.
      assert(relayed.storage.bytesPerSecond <= STORAGE_BYTES / ((STORAGE_BYTES - BURST) / RATE),
        `relay exceeded its rate limit: ${relayed.storage.bytesPerSecond}`);
      assert.equal(typeof await viaOf(a, z), 'string', 'the transfer must have been relayed');
      return relayed;
    });
    await phase('failover', async () => {
      const used = await relayOf();
      let switchMs;
      await exchange(room, a, z, 'failover', { count: 300, intervalMs: 20, during: async () => {
        await delay(1000);
        await kill(used); // SIGKILL
        const killed = performance.now();
        relays = relays.filter(relay => relay !== used);
        await until(() => Promise.all([viaOf(a, z), viaOf(z, a)]), via => via.every(id => id === relays[0].node),
          CONNECT_MS, 'both ends moved to the other relay');
        switchMs = Math.round(performance.now() - killed);
      } });
      for (const [client, peer] of [[a, z], [z, a]]) assert.deepEqual(await peerEvents(client, peer), ['connected']);
      return { switchMs };
    });
    await phase('all-relays-lost-and-recovered', async () => {
      await kill(relays[0]);
      const killed = performance.now();
      await Promise.all([waitEvents(a, z, ['connected', 'disconnected']), waitEvents(z, a, ['connected', 'disconnected'])]);
      const downMs = Math.round(performance.now() - killed);
      relays = [await make('native', 'm3', { serve: true })];
      const restored = performance.now();
      await Promise.all([a, z].map(client => waitEvents(client, relays[0], ['connected'], 120000)));
      const relayUpMs = Math.round(performance.now() - restored);
      const expected = ['connected', 'disconnected', 'connected'];
      await Promise.all([waitEvents(a, z, expected, 120000), waitEvents(z, a, expected, 120000)]);
      const upMs = Math.round(performance.now() - restored);
      await exchange(room, a, z, 'recovered', { count: 50 });
      return { downMs, relayUpMs, upMs };
    });
    await phase('upgrade-to-direct', async () => {
      let upgradeMs;
      for (const client of [a, z]) await client.page.evaluate(() => { window.qaBlockDirect = false; });
      const started = performance.now();
      let upgraded = false;
      const sends = [];
      await exchange(room, a, z, 'upgrade', { count: 1, during: async () => {
        // Keep traffic flowing until the switch has happened.
        for (let index = 0; !upgraded; index++) {
          await Promise.all([send(a, z, room, `flow:${index}:`), send(z, a, room, `flow:${index}:`)]);
          sends.push(index);
          if (index % 10 === 0) upgraded = !(await viaOf(a, z)) && !(await viaOf(z, a));
          assert(performance.now() - started < 180000, 'direct link never took over');
          await delay(20);
        }
        upgradeMs = Math.round(performance.now() - started);
      } });
      for (const client of [a, z]) {
        await until(() => received(client, 'flow:'), got => got.length >= sends.length, CONNECT_MS, 'flow received');
        assert.deepEqual(await received(client, 'flow:'), sends, `${client.name}: no loss across the upgrade`);
      }
      const expected = ['connected', 'disconnected', 'connected'];
      for (const [client, peer] of [[a, z], [z, a]]) assert.deepEqual(await peerEvents(client, peer), expected);
      await checkDirect(room, a, z);
      await checkDirect(room, z, a);
      const direct = { rtt: await roundTrips(room, a, z), storage: await storageTransfer(a, z, 0x26a50002) };
      return { upgradeMs, messages: sends.length, direct };
    });
    // The same pair in a second room without a relay: each room has its own row.
    if (!args.nd) await phase('same-peer-in-two-rooms', async () => {
      const second = `${room}-second`;
      for (const client of [a, z]) await client.command({ op: 'join', room: second });
      for (const client of [a, z]) await client.command({ op: 'position', room: second, position: [1, 0, 0] });
      for (const [client, peer] of [[a, z], [z, a]]) {
        const rows = await until(() => routesOf(client, peer),
          got => got.length === 2 && got.every(row => row.state === 'connected'), CONNECT_MS, 'both rooms connected');
        assert.deepEqual(rows.map(row => [row.room, row.path]).sort(), [[room, 'webrtc'], [second, 'webrtc']]);
      }
      for (const client of [a, z]) await client.command({ op: 'leave', room: second });
      await until(() => routesOf(a, z), rows => rows.length === 1, CONNECT_MS, 'the left room is gone');
      await checkDirect(room, a, z);
    });
    if (args.nd) await phase('nd-direct-aoi', async () => checkNd(room, a, z, undefined));
    await phase('relayed-after-direct-lost', async () => {
      const before = await peerEvents(a, z);
      // Break the established pair the way a network change would.
      for (const client of [a, z]) await client.page.evaluate(() => { window.qaBlockDirect = true; });
      await kill(z);
      await until(() => peerEvents(a, z), events => events.length === before.length + 1, CONNECT_MS, 'peer loss seen');
      z = await make('browser', 'z', {});
      await waitEvents(a, z, [...before, 'disconnected', 'connected'], 120000);
      await exchange(room, a, z, 'rejoined', { count: 50 });
      assert.equal(await viaOf(a, z), relays[0].node);
    });
  });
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
