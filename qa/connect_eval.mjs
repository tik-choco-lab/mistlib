// Repeated connection evaluation of already-built (e.g. published) artifacts on one machine.
// Each trial starts a fresh loopback Nostr relay and fresh peers with no ICE servers, then
// measures first connection, direct and broadcast messages, reconnection, and storage transfer. Unlike
// suite.mjs this is an evaluation, not a gate: it records every outcome and exits 0 unless
// the harness itself fails (or --require-all is set and a step failed).
//
//   node qa/connect_eval.mjs --a native --b native --native ./libmistlib.so --trials 20 --out r.json
//   node qa/connect_eval.mjs --a chromium --b native --native ./libmistlib.so \
//     --package ./tik-choco-mistlib-<version>.tgz --trials 20 --out r.json
import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { readFile, writeFile, mkdir, rm } from 'node:fs/promises';
import { cpus, release } from 'node:os';
import { resolve, dirname, join } from 'node:path';
import { parseArgs } from 'node:util';
import { setTimeout as delay } from 'node:timers/promises';
import { nativeClient, browserClient, until } from './clients.mjs';
import { hostPackage } from './host.mjs';
import { startRelay } from './relay.mjs';
import { STEPS, summarize, formatSummary } from './connect_eval_summary.mjs';

const KINDS = ['native', 'chromium', 'firefox', 'webkit'];
const { values: args } = parseArgs({ options: {
  a: { type: 'string' }, b: { type: 'string' }, native: { type: 'string' }, 'native-b': { type: 'string' },
  package: { type: 'string' }, 'package-b': { type: 'string' },
  trials: { type: 'string', default: '10' }, messages: { type: 'string', default: '32' },
  'transfer-bytes': { type: 'string', default: '262144' },
  'connect-deadline-ms': { type: 'string', default: '30000' }, 'delivery-deadline-ms': { type: 'string', default: '10000' },
  'outage-ms': { type: 'string', default: '2000' }, 'rejoin-side': { type: 'string', default: 'b' }, steps: { type: 'string', default: STEPS.join(',') },
  label: { type: 'string', default: '' }, out: { type: 'string' }, 'require-all': { type: 'boolean', default: false },
} });
const integer = (key, min) => {
  const value = Number(args[key]);
  if (!Number.isInteger(value) || value < min) throw new Error(`--${key} must be an integer >= ${min}`);
  return value;
};
const kinds = [args.a, args.b];
for (const [index, kind] of kinds.entries()) {
  if (!KINDS.includes(kind)) throw new Error(`--${'ab'[index]} must be one of ${KINDS.join(', ')}`);
}
if (!args.out) throw new Error('--out is required');
if (kinds.includes('native') && !args.native) throw new Error('--native is required for a native peer');
if (args['native-b'] && kinds[1] !== 'native') throw new Error('--native-b needs --b native');
if (args['package-b'] && kinds[1] === 'native') throw new Error('--package-b needs a browser on side B');
if ((kinds[0] !== 'native' || (kinds[1] !== 'native' && !args['package-b'])) && !args.package) {
  throw new Error('--package is required for a browser peer without --package-b');
}
const trials = integer('trials', 1), messages = integer('messages', 1);
const transferBytes = integer('transfer-bytes', 1);
const connectDeadline = integer('connect-deadline-ms', 1), deliveryDeadline = integer('delivery-deadline-ms', 1);
const outageMs = integer('outage-ms', 0);
// Which peer leaves and joins again in the rejoin step (default b, as before).
const rejoinSide = args['rejoin-side'];
if (!['a', 'b'].includes(rejoinSide)) throw new Error('--rejoin-side must be a or b');
const selected = args.steps.split(',').map(step => step.trim()).filter(Boolean);
for (const step of selected) if (!STEPS.includes(step)) throw new Error(`unknown step ${step}; steps: ${STEPS.join(',')}`);
if (!selected.includes('first')) throw new Error('--steps must include first: every other step needs a connection');

const output = resolve(args.out);
const logs = output.replace(/\.json$/, '') + '-logs';
await rm(logs, { recursive: true, force: true });
await mkdir(dirname(output), { recursive: true });
const sha256 = async file => createHash('sha256').update(await readFile(file)).digest('hex');
const artifact = async file => file ? { path: resolve(file), sha256: await sha256(file) } : undefined;
const artifacts = { native: await artifact(args.native), nativeB: await artifact(args['native-b']),
  package: await artifact(args.package), packageB: await artifact(args['package-b']) };
const sides = Object.fromEntries(kinds.map((kind, index) => ['ab'[index], { kind, artifact: kind === 'native'
  ? (index ? artifacts.nativeB ?? artifacts.native : artifacts.native)
  : (index ? artifacts.packageB ?? artifacts.package : artifacts.package) }]));
const report = {
  schema: 1, label: args.label, startedAt: new Date().toISOString(), kinds,
  host: { platform: process.platform, arch: process.arch, osRelease: release(), cpus: cpus().length, node: process.version },
  artifacts, sides,
  clients: [], browserVersions: {},
  config: { trials, messages, connectDeadlineMs: connectDeadline, deliveryDeadlineMs: deliveryDeadline, outageMs, rejoinSide,
    transferBytes, steps: selected, relay: 'loopback (qa/relay.mjs)', iceServers: [] },
  trials: [], summary: null, harnessError: null,
};

const browsers = {};
const hosts = [];
const browserType = async kind => browsers[kind] ??= (await import('playwright'))[kind];

async function launch(trial, index, directory, name, node, config) {
  const started = performance.now();
  const side = 'ab'[index], { kind, artifact } = sides[side];
  const client = kind === 'native' ? await nativeClient(artifact.path, directory, name)
    : await browserClient(await browserType(kind), (hosts[index] ?? hosts[0]).url, directory, name, { trace: false });
  try {
    trial.clients.push({ side, kind, name, ...await client.info() });
    if (client.browserVersion) report.browserVersions[kind] = client.browserVersion;
    await client.command({ op: 'init', node, config });
    return { client, startupMs: performance.now() - started };
  } catch (error) { await client.close().catch(() => {}); throw error; }
}

async function runTrial(index) {
  const nonce = randomUUID();
  // Alternate which peer has the lower NodeId, so both initiator roles are measured.
  const ids = index % 2 === 0 ? [`a-${nonce}`, `z-${nonce}`] : [`z-${nonce}`, `a-${nonce}`];
  const trial = { index, initiator: ids[0] < ids[1] ? 'a' : 'b', startupMs: {}, clients: [], steps: {} };
  report.trials.push(trial);
  const directory = join(logs, `trial-${index}`);
  await mkdir(directory, { recursive: true });
  const relay = await startRelay();
  const config = { iceServers: [], aoiRange: 100, signaling: { mode: 'nostr', nostr: {
    relays: [relay.url], inviteSalt: 'connect-eval', inviteCode: nonce } } };
  const room = `eval-${nonce}`;
  const clients = [];
  let generation = 0, batch = 0;
  const start = async side => {
    const launched = await launch(trial, side, directory, `${'ab'[side]}-${generation++}`, ids[side], config);
    clients[side] = launched.client;
    return launched.startupMs;
  };
  const capture = async client => {
    const record = trial.clients.find(entry => entry.name === client.name);
    Object.assign(record, await client.info().catch(() => ({})));
  };
  const marks = () => Promise.all(clients.map(client => client.events().then(events => events.length)));
  const sawFrom = (side, mark, kind, from) => events => events.slice(mark).some(event =>
    event.kind === kind && event.sender === ids[from] && event.room === room);
  const connected = async (mark, description) => {
    const started = performance.now();
    await Promise.all(clients.map((client, side) => until(() => client.events(),
      sawFrom(side, mark[side], 'connected', 1 - side), connectDeadline, `${description}: ${'ab'[side]} connected`)));
    return performance.now() - started;
  };
  // Every message carries a unique label. Direct messages must also arrive in order.
  const exchange = async (broadcast = false) => {
    const label = `eval:${nonce}:${batch++}:`;
    const expected = [[], []];
    const mark = await marks();
    const started = performance.now();
    for (let n = 0; n < messages; n++) {
      for (let sender = 0; sender < 2; sender++) {
        const data = Array.from(Buffer.concat([Buffer.from(`${label}${sender}:${n}:`), Buffer.from([0, 128, 255, n % 256])]));
        expected[1 - sender].push(JSON.stringify(data));
        // An empty target in send_message_in_room broadcasts within that room.
        await clients[sender].command({ op: 'send', room, target: broadcast ? '' : ids[1 - sender], data });
      }
    }
    const received = async side => (await clients[side].events()).slice(mark[side]).filter(event =>
      event.kind === 'raw' && Buffer.from(event.data).toString().startsWith(label)).map(event => {
      assert.equal(event.sender, ids[1 - side], 'sender'); assert.equal(event.room, room, 'room');
      return JSON.stringify(event.data);
    });
    // Per receiving side, so a hold in one direction (e.g. an old peer's stale sequence after a
    // rejoin) is visible apart from the overall time. `a` is the time until side A had them all.
    const receivedMs = {};
    await Promise.all([0, 1].map(side => until(() => received(side), got => got.length >= expected[side].length,
      deliveryDeadline, `${'ab'[side]} received ${messages} messages`).then(() => {
      receivedMs['ab'[side]] = Math.round(performance.now() - started);
    })));
    const deliveryMs = performance.now() - started;
    await delay(300); // late duplicates would land here
    for (const side of [0, 1]) {
      const got = await received(side);
      if (broadcast) assert.deepEqual(got.sort(), expected[side].sort(), `${'ab'[side]}: exact broadcast bytes, no duplicates`);
      else assert.deepEqual(got, expected[side], `${'ab'[side]}: exact bytes, order, no duplicates`);
    }
    return { sent: messages * 2, received: messages * 2, deliveryMs, receivedMs };
  };
  // Crash B, wait until A notices, start a fresh B under the same NodeId, and reconnect.
  const restartB = async () => {
    const mark = await marks();
    const stopped = performance.now();
    await clients[1].close();
    await until(() => clients[0].events(), sawFrom(0, mark[0], 'disconnected', 1), connectDeadline, 'a observed b crash');
    const detectMs = performance.now() - stopped;
    trial.startupMs.bRestarts = [...(trial.startupMs.bRestarts ?? []), await start(1)];
    const joinMark = [(await clients[0].events()).length, 0];
    await clients[1].command({ op: 'join', room });
    const connectMs = await connected(joinMark, 'restart');
    return { detectMs, connectMs };
  };
  const actions = {
    first: async () => {
      const mark = await marks();
      await Promise.all(clients.map(client => client.command({ op: 'join', room })));
      return { connectMs: await connected(mark, 'first') };
    },
    messages: exchange,
    rejoin: async () => {
      const [mover, stayer] = rejoinSide === 'a' ? [0, 1] : [1, 0];
      const mark = await marks();
      const left = performance.now();
      await clients[mover].command({ op: 'leave', room });
      await until(() => clients[stayer].events(), sawFrom(stayer, mark[stayer], 'disconnected', mover), connectDeadline,
        `${'ab'[stayer]} observed ${'ab'[mover]} leave`);
      const disconnectObservedMs = performance.now() - left;
      const joinMark = await marks();
      await clients[mover].command({ op: 'join', room });
      const connectMs = await connected(joinMark, 'rejoin');
      return { side: 'ab'[mover], disconnectObservedMs, connectMs, ...await exchange() };
    },
    restart: async () => ({ ...await restartB(), ...await exchange() }),
    'signaling-recovery': async () => {
      relay.outage();
      await delay(outageMs);
      relay.faults.offline = false;
      return { ...await restartB(), ...await exchange() };
    },
    broadcast: () => exchange(true),
    transfer: async () => {
      const result = {};
      const cids = [];
      // Different first bytes ensure different content even with --transfer-bytes 1.
      for (const [sender, seed] of [0x19a50001, 0x91a50002].entries()) {
        const direction = sender === 0 ? 'aToB' : 'bToA';
        try {
          const started = performance.now();
          const { cid, ...expected } = await clients[sender].command({ op: 'store-generated', seed, size: transferBytes });
          assert(cid && !cids.includes(cid), 'expected a distinct CID per direction');
          cids.push(cid);
          assert.equal(expected.size, transferBytes, 'stored size');
          assert.match(expected.sha256, /^[0-9a-f]{64}$/, 'stored SHA-256');
          assert.deepEqual(await clients[1 - sender].command({ op: 'get-digest', cid }), expected, 'fetched size and SHA-256');
          result[`${direction}Ms`] = performance.now() - started;
        } catch (error) { throw new Error(`${direction}: ${error.message}`); }
      }
      return { ...result, cids, bytesPerDirection: transferBytes };
    },
  };
  try {
    [trial.startupMs.a, trial.startupMs.b] = [await start(0), await start(1)];
    let blocked = null;
    for (const step of STEPS) {
      if (!selected.includes(step)) { trial.steps[step] = { status: 'not-run', reason: 'excluded' }; continue; }
      if (blocked) { trial.steps[step] = { status: 'not-run', reason: `blocked by ${blocked}` }; continue; }
      if (step === 'restart' || step === 'signaling-recovery') await capture(clients[1]);
      const started = performance.now();
      try {
        trial.steps[step] = { status: 'passed', ...await actions[step]() };
      } catch (error) {
        trial.steps[step] = { status: 'failed', elapsedMs: performance.now() - started, error: String(error.message || error) };
        blocked = step;
      }
      const result = trial.steps[step];
      const timings = Object.entries(result).filter(([key, value]) => key.endsWith('Ms') && typeof value === 'number')
        .map(([key, value]) => `${key}=${Math.round(value)}`).join(' ');
      console.log(`trial ${index} ${step}: ${result.status.toUpperCase()} ${timings}${result.error ? ` (${result.error})` : ''}`);
    }
  } catch (error) {
    const reason = String(error.message || error);
    if (reason.includes('unsupported by ')) {
      trial.steps.first = { status: 'failed', error: reason };
      for (const step of STEPS.slice(1)) {
        trial.steps[step] = { status: 'not-run', reason: selected.includes(step) ? 'blocked by first' : 'excluded' };
      }
      console.log(`trial ${index} first: FAILED (${reason})`);
    } else {
      // Report infrastructure errors separately from failed connection steps.
      trial.error = String(error.stack || error);
      for (const step of STEPS) trial.steps[step] ??= { status: 'not-run', reason: 'peer startup failed' };
      console.log(`trial ${index}: startup FAILED (${reason})`);
    }
  } finally {
    for (const client of clients) {
      if (!client) continue;
      await capture(client);
      await client.close().catch(() => {});
    }
    await relay.close();
  }
}

try {
  if (args.package) hosts[0] = await hostPackage(args.package);
  if (args['package-b']) hosts[1] = await hostPackage(args['package-b']);
  for (let index = 0; index < trials; index++) await runTrial(index);
  if (report.trials.every(trial => trial.error)) throw new Error(`no trial could start its peers: ${report.trials[0].error}`);
} catch (error) {
  report.harnessError = String(error.stack || error);
  process.exitCode = 2;
} finally {
  for (const result of await Promise.allSettled(hosts.filter(Boolean).map(host => host.close()))) {
    if (result.status === 'rejected') {
      report.harnessError ??= String(result.reason.stack || result.reason);
      process.exitCode = 2;
    }
  }
  const unique = new Map();
  for (const { clients } of report.trials) {
    for (const { name, ...info } of clients) unique.set(JSON.stringify(info), info);
  }
  report.clients = [...unique.values()];
  report.finishedAt = new Date().toISOString();
  report.summary = summarize(report.trials);
  await writeFile(output, JSON.stringify(report, null, 2) + '\n');
  console.log(`\n${kinds.join('-')} ${args.label}`.trim());
  console.log(report.clients.map(client => `${client.kind}: ${client.version} (${client.commit?.slice(0, 7)})`).join(', '));
  console.log(formatSummary(report.summary));
  console.log(`report: ${output}`);
  if (args['require-all'] && Object.values(report.summary).some(step => step.failed > 0)) process.exitCode ||= 1;
}
