#!/usr/bin/env node
// Three peers (four for restart-stalled) on a loopback relay, every peer sending numbered ReliableOrdered messages to every
// other one while a single event happens. Reports order, duplicates and losses per stream.
// It only reports: published builds lose messages sent during a restart, so compare two builds of b
// instead of expecting zero. Messages the library took without a route count as lost in both.
//   late-b, late-c    that peer joins while the other two are already exchanging
//   relayed           a and b are never connected directly; c forwards everything
//   relayed-direct    the same, then a and b connect directly while sending
//   restart           b crashes and starts again under the same NodeId, all connected directly
//   relayed-restart   the same with a and b only connected through c
//   restart-direct    relayed before the crash; the new b can reach a and c directly
//   restart-c-late    the same, but c's signaling reaches the new b only after a is connected
//   restart-stalled   four peers in a line a-d-c-b; the new b reaches a directly while d is paused, then
//                     c, and only then d resumes and forwards what a sent before the direct link
//   outage            only the relay goes down and comes back; nobody restarts
//   recovery          the relay goes down, b crashes, the relay comes back, b starts again
import { parseArgs } from 'node:util';
import { randomUUID } from 'node:crypto';
import { mkdir, rm, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { browserClient, nativeClient, until } from './clients.mjs';
import { hostPackage } from './host.mjs';
import { startRelay } from './relay.mjs';
import { checkStream } from './room_order_check.mjs';

const SCENARIOS = ['late-b', 'late-c', 'relayed', 'relayed-direct', 'restart', 'relayed-restart',
  'restart-direct', 'restart-c-late', 'restart-stalled', 'outage', 'recovery'];
const { values: args } = parseArgs({ options: {
  // <native|chromium|firefox>:<library or package>
  a: { type: 'string' }, b: { type: 'string' }, c: { type: 'string' }, d: { type: 'string' },
  scenario: { type: 'string' }, trials: { type: 'string', default: '6' }, jobs: { type: 'string', default: '3' },
  'interval-ms': { type: 'string', default: '40' }, 'c-late-ms': { type: 'string', default: '1500' }, out: { type: 'string' },
  'pause-after-ms': { type: 'string', default: '5700' }, order: { type: 'string' },
} });
if (!SCENARIOS.includes(args.scenario)) throw new Error(`--scenario must be one of ${SCENARIOS.join(', ')}`);
if (!args.out) throw new Error('--out is required');
const stalled = args.scenario === 'restart-stalled';
const PEERS = stalled ? ['a', 'b', 'c', 'd'] : ['a', 'b', 'c'];
const peers = Object.fromEntries(PEERS.map(peer => {
  const [, kind, path] = /^(native|chromium|firefox):(.+)$/.exec(args[peer] ?? '') ?? [];
  if (!kind) throw new Error(`--${peer} must be <native|chromium|firefox>:<path>`);
  return [peer, { kind, path: resolve(path) }];
}));
if (stalled && peers.d.kind !== 'native') throw new Error('--d must be native');
const scenario = args.scenario, interval = Number(args['interval-ms']);
const relayedFirst = ['relayed', 'relayed-direct', 'relayed-restart', 'restart-direct', 'restart-c-late', 'restart-stalled'].includes(scenario);
const restarts = ['restart', 'relayed-restart', 'restart-direct', 'restart-c-late', 'restart-stalled', 'recovery'].includes(scenario);
const output = resolve(args.out), logs = output.replace(/\.json$/, '') + '-logs';
await rm(logs, { recursive: true, force: true });
await mkdir(dirname(output), { recursive: true });
const report = { schema: 1, scenario, kinds: PEERS.map(peer => peers[peer].kind), intervalMs: interval, trials: [] };
// Signaling glare is decided by comparing ids, so rotate them.
const ORDERS = ['amz', 'azm', 'maz', 'mza', 'zam', 'zma'];

async function runTrial(index) {
  const order = args.order ?? ORDERS[index % 6];
  const nonce = randomUUID(), room = `room-order-${nonce}`, directory = join(logs, `trial-${index}`);
  await mkdir(directory, { recursive: true });
  const ids = Object.fromEntries(PEERS.map((peer, i) => [peer, `${(order + 'p')[i]}-${nonce}`]));
  const trial = { index, order, builds: {}, streams: {} };
  report.trials.push(trial);
  const relay = await startRelay(), clients = {}, starts = {}, epoch = performance.now();
  const opened = new Set();
  const start = async (peer, name = peer) => {
    const { kind, host, path } = peers[peer];
    const client = kind === 'native' ? await nativeClient(path, directory, name)
      : await browserClient((await import('playwright'))[kind], host.url, directory, name, { trace: false });
    opened.add(client);
    trial.builds[name] = await client.info();
    await client.command({ op: 'init', node: ids[peer], config: { iceServers: [], aoiRange: 100,
      signaling: { mode: 'nostr', nostr: { relays: [`${relay.url}/${peer}`], inviteSalt: 'room-order', inviteCode: nonce } } } });
    starts[peer] = performance.now();
    await client.command({ op: 'join', room });
    clients[peer] = client;
  };
  const eventsOf = async peer => (await clients[peer].events()).filter(event => event.room === room);
  const saw = (at, kind, from, mark = 0, timeout = 45000) => until(() => eventsOf(at),
    events => events.slice(mark).some(event => event.kind === kind && event.sender === ids[from]), timeout, `${at} saw ${kind} ${from}`)
    .then(() => performance.now());
  const pair = (x, y) => Promise.all([saw(x, 'connected', y), saw(y, 'connected', x)]);
  const received = async (from, to) => (await eventsOf(to)).filter(event => event.kind === 'raw' && event.sender === ids[from])
    .map(event => Buffer.from(event.data).toString()).filter(text => text.startsWith('n')).map(text => Number(text.slice(1)));
  const raw = (from, to, text) => clients[from].command({ op: 'send', room, target: to ? ids[to] : '', data: Array.from(Buffer.from(text)) });

  // accepted: every send the library took, per stream, with its time.
  const streams = PEERS.flatMap(from => PEERS.filter(to => to !== from).map(to => ({ from, to, accepted: [] })));
  let sending = true;
  const pump = async stream => {
    for (let n = 0; sending; n++) {
      const at = performance.now();
      if (clients[stream.from] && await raw(stream.from, stream.to, `n${n}`).then(() => true, () => false)) stream.accepted.push({ n, at });
      await delay(interval);
    }
  };
  let pumping = Promise.resolve();
  const startPumps = () => { pumping = Promise.all(streams.map(pump)); };
  const block = (x, y) => { relay.hold(x, y); relay.hold(y, x); };
  // After a restart the held events belong to the old process, so drop them.
  const unblock = (x, y, options) => { relay.release(x, y, options); relay.release(y, x, options); };
  const links = stalled ? ['ad', 'dc', 'cb'] : relayedFirst ? ['ac', 'bc'] : ['ab', 'ac', 'bc'];
  try {
    if (relayedFirst) block('a', 'b');
    if (stalled) { block('a', 'c'); block('d', 'b'); }
    const late = { 'late-b': 'b', 'late-c': 'c' }[scenario];
    const first = PEERS.filter(peer => peer !== late);
    await Promise.all(first.map(peer => start(peer)));
    for (const [x, y] of links) if (first.includes(x) && first.includes(y)) await pair(x, y);
    if (relayedFirst) {
      // A broadcast forwarded by c teaches both ends the route through c.
      const heard = (at, from) => eventsOf(at).then(events => events.some(event => event.kind === 'raw' && event.sender === ids[from]));
      await until(async () => {
        await raw('a', '', 'route'); await raw('b', '', 'route');
        await delay(200);
        return (await heard('b', 'a')) && (await heard('a', 'b'));
      }, Boolean, 20000, 'a and b hear each other through c');
    }
    startPumps();
    // Routes through c are forgotten whenever a direct attempt fails, so keep teaching them.
    if (['relayed', 'relayed-direct', 'relayed-restart', 'restart-direct'].includes(scenario)) pumping = Promise.all([pumping, (async () => {
      while (sending) {
        for (const peer of ['a', 'b']) if (clients[peer]) await raw(peer, '', 'route').catch(() => {});
        await delay(500);
      }
    })()]);
    await delay(1500);
    let from = 0; // only judge losses of messages sent after this
    if (late) { await start(late); await Promise.all(first.map(peer => pair(peer, late))); }
    if (scenario === 'relayed-direct') { unblock('a', 'b'); await pair('a', 'b'); }
    if (scenario === 'outage') { relay.outage(); await delay(4000); relay.faults.offline = false; await delay(4000); }
    if (restarts) {
      if (scenario === 'recovery') { relay.outage(); await delay(2000); }
      const marks = { a: (await eventsOf('a')).length, c: (await eventsOf('c')).length };
      const old = clients.b;
      clients.b = undefined;
      await old.close();
      relay.faults.offline = false;
      await saw('c', 'disconnected', 'b', marks.c);
      if (!relayedFirst) await saw('a', 'disconnected', 'b', marks.a);
      const cLate = scenario === 'restart-c-late' || stalled;
      if (cLate) relay.hold('c', 'b');
      if (cLate || scenario === 'restart-direct') unblock('a', 'b', { discard: true });
      for (const peer of ['a', 'c']) marks[peer] = (await eventsOf(peer)).length;
      await start('b', 'b-restarted');
      from = starts.b;
      // 0.7.x signals over its remembered route first and only falls back to the relay after about 9 s,
      // and forgets that route after about 6 s, so pause d just before: a longer pause costs d its links.
      let pausedAt;
      const pausing = stalled && delay(Number(args['pause-after-ms'])).then(() => { process.kill(clients.d.pid, 'SIGSTOP'); pausedAt = performance.now(); });
      if (pausing) pausing.catch(() => {}); // d is gone when the trial failed meanwhile
      if (scenario !== 'relayed-restart') {
        const times = await Promise.all([saw('b', 'connected', 'a'), saw('a', 'connected', 'b', marks.a)]);
        trial.abConnectedMs = Math.round(Math.max(...times) - from);
      }
      if (cLate) { await pausing; await delay(stalled ? 200 : Number(args['c-late-ms'])); relay.release('c', 'b'); }
      trial.bcConnectedMs = Math.round(Math.max(...await Promise.all([saw('b', 'connected', 'c'), saw('c', 'connected', 'b', marks.c)])) - from);
      if (stalled) { await delay(200); process.kill(clients.d.pid, 'SIGCONT'); trial.stallMs = Math.round(performance.now() - pausedAt); }
    }
    trial.firstDeliveryMs = {};
    trial.direct = {}; // whether a and b ever saw each other directly
    for (const [x, y] of ['ab', 'ba']) trial.direct[x + y] = (await eventsOf(x)).some(event => event.kind === 'connected' && event.sender === ids[y]);
    const judged = streams.filter(stream => !restarts || stream.to === 'b');
    const t = late || restarts ? starts[late ?? 'b'] : 0;
    await Promise.all(streams.map(async ({ from: x, to }) => {
      if (t && to !== (late ?? 'b')) return;
      await until(() => received(x, to), list => list.length > 0, 25000, `${to} received from ${x}`);
      trial.firstDeliveryMs[`${x}>${to}`] = Math.round(performance.now() - t);
    }));
    await delay(2500);
    sending = false;
    await pumping;
    await Promise.all(judged.map(({ from: x, to, accepted }) => until(() => received(x, to),
      list => list.includes(accepted.at(-1)?.n), 20000, `${to} received the last message from ${x}`).catch(() => {})));
    await delay(500);
    // When d lost a link while paused, what it held is gone for every build of b: leave that trial out.
    if (stalled) trial.forwarderKept = !(await Promise.all(['a', 'c'].map(eventsOf))).flat()
      .some(event => event.kind === 'disconnected' && event.sender === ids.d);
    for (const { from: x, to, accepted } of streams) {
      // A restarted b has no record of what its predecessor received, and its own numbering went on.
      const since = restarts && to === 'b' ? from : 0;
      trial.streams[`${x}>${to}`] = checkStream(await received(x, to), accepted, since);
    }
  } catch (error) {
    trial.error = String(error.message || error);
  } finally {
    sending = false;
    await pumping;
    trial.durationMs = Math.round(performance.now() - epoch);
    for (const client of opened) await client.close().catch(() => {});
    await relay.close();
  }
  console.log(JSON.stringify(trial));
}

const hosts = [];
try {
  for (const peer of Object.values(peers)) if (peer.kind !== 'native') hosts.push(peer.host = await hostPackage(peer.path));
  let next = 0;
  await Promise.all(Array.from({ length: Number(args.jobs) }, async () => { while (next < Number(args.trials)) await runTrial(next++); }));
  report.trials.sort((x, y) => x.index - y.index);
} finally {
  await Promise.allSettled(hosts.map(host => host.close()));
  await writeFile(output, JSON.stringify(report, null, 2) + '\n');
}
