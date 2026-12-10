// Repeated connection trials on one host, against a loopback-only Nostr relay.
//
// Each trial starts fresh peers and measures, in order:
//   first-connect  both peers call join; time until each reports PeerConnected
//   exchange       messages each way, checked for exact bytes and per-sender order
//   rejoin         peer 1 leaves and joins again; time from join until both report PeerConnected
//   restart        peer 1's process is killed and immediately relaunched under the same
//                  NodeId (an app crash and relaunch); time from the new join until both
//                  report PeerConnected
//   crash-detect   peer 1 is killed and not relaunched; time until peer 0 reports
//                  PeerDisconnected
// Every step after a reconnect repeats the exchange, timed from the first send until
// both peers hold every message. When a step fails, the later
// steps of that trial are recorded as "not-run", never as failures or passes.
//
// Nothing leaves the machine: the relay listens on 127.0.0.1 and iceServers is empty.
//
//   node qa/connect_bench.mjs --native path/libmistlib.so [--package mistlib.tgz]
//        [--pairs native-native,browser-browser,browser-native,native-browser]
//        [--trials 10] [--messages 16] --out qa/results/connect.json
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { execFileSync } from 'node:child_process';
import { tmpdir, platform, arch, release } from 'node:os';
import { dirname, join, resolve, sep } from 'node:path';
import { parseArgs } from 'node:util';
import { fileURLToPath } from 'node:url';
import { browserClient, nativeClient, until } from './clients.mjs';
import { startRelay } from './relay.mjs';

export const STEPS = ['first-connect', 'exchange', 'rejoin', 'rejoin-exchange', 'restart', 'restart-exchange', 'crash-detect'];

export function percentile(values, p) {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.max(0, Math.ceil(p * sorted.length) - 1)];
}

// Summarize trials into per-pair, per-step attempt/success counts and timings.
export function summarize(trials) {
  const pairs = {};
  for (const trial of trials) {
    const pair = pairs[trial.pair] ??= Object.fromEntries(STEPS.map(step => [step, { attempted: 0, passed: 0, notRun: 0, ms: [] }]));
    for (const step of STEPS) {
      const result = trial.steps[step], entry = pair[step];
      if (!result || result.status === 'not-run') { entry.notRun++; continue; }
      entry.attempted++;
      if (result.status === 'pass') {
        entry.passed++;
        if (typeof result.ms === 'number') entry.ms.push(result.ms);
      }
    }
  }
  for (const pair of Object.values(pairs)) {
    for (const [step, entry] of Object.entries(pair)) {
      const ms = entry.ms;
      pair[step] = { attempted: entry.attempted, passed: entry.passed, notRun: entry.notRun,
        successRate: entry.attempted ? entry.passed / entry.attempted : null,
        p50Ms: percentile(ms, 0.5), p95Ms: percentile(ms, 0.95), maxMs: ms.length ? Math.max(...ms) : null };
    }
  }
  return pairs;
}

const round = value => value === null ? '-' : String(Math.round(value));

export function markdown(report) {
  const lines = [`Run ${report.startedAt} on ${report.host.platform}-${report.host.arch}, node ${report.host.node}` +
    (report.browserVersion ? `, ${report.browser} ${report.browserVersion}` : ''), ''];
  lines.push('Engines: ' + Object.entries(report.engines).map(([kind, info]) =>
    `${kind} ${info.version} (${info.commit?.slice(0, 7) ?? 'unknown'}${info.dirty ? ', dirty' : ''})`).join('; '), '');
  lines.push('| Pair | Step | Passed / attempted | Not run | p50 ms | p95 ms | max ms |', '| --- | --- | --- | --- | --- | --- | --- |');
  for (const [pair, steps] of Object.entries(report.summary)) {
    for (const [step, s] of Object.entries(steps)) {
      lines.push(`| ${pair} | ${step} | ${s.passed} / ${s.attempted} | ${s.notRun} | ${round(s.p50Ms)} | ` +
        `${round(s.p95Ms)} | ${round(s.maxMs)} |`);
    }
  }
  return lines.join('\n') + '\n';
}

async function hostPackage(packagePath) {
  const app = await mkdtemp(join(tmpdir(), 'mistlib-connect-bench-'));
  await writeFile(join(app, 'package.json'), '{"private":true}');
  execFileSync('npm', ['install', '--ignore-scripts', '--offline', '--no-audit', '--no-fund',
    '--cache', join(app, '.npm'), '--prefix', app, resolve(packagePath)], { stdio: 'pipe' });
  const server = createServer(async (req, res) => {
    try {
      if (req.url === '/') { res.setHeader('Content-Type', 'text/html'); return res.end('<!doctype html><title>MistLib bench</title>'); }
      const path = resolve(app, '.' + new URL(req.url, 'http://localhost').pathname);
      if (!path.startsWith(app + sep)) { res.writeHead(403); return res.end(); }
      const data = await readFile(path);
      res.setHeader('Content-Type', path.endsWith('.wasm') ? 'application/wasm' : 'text/javascript');
      res.end(data);
    } catch { res.writeHead(404); res.end(); }
  });
  await new Promise(done => server.listen(0, '127.0.0.1', done));
  return { url: `http://127.0.0.1:${server.address().port}`,
    async close() { await new Promise(done => server.close(done)); await rm(app, { recursive: true, force: true }); } };
}

async function main() {
  const { values: args } = parseArgs({ options: {
    native: { type: 'string' }, package: { type: 'string' }, browser: { type: 'string', default: 'chromium' },
    pairs: { type: 'string' }, trials: { type: 'string', default: '10' }, messages: { type: 'string', default: '16' },
    'connect-deadline-ms': { type: 'string', default: '30000' }, 'delivery-deadline-ms': { type: 'string', default: '10000' },
    label: { type: 'string', default: '' }, out: { type: 'string' } } });
  assert(args.out, '--out is required');
  const pairs = (args.pairs ?? (args.package ? 'native-native,browser-browser,browser-native,native-browser' : 'native-native'))
    .split(',').map(pair => pair.split('-'));
  for (const kinds of pairs) {
    assert(kinds.length === 2 && kinds.every(kind => ['native', 'browser'].includes(kind)), `bad pair ${kinds.join('-')}`);
    if (kinds.includes('native')) assert(args.native, '--native is required for native pairs');
    if (kinds.includes('browser')) assert(args.package, '--package is required for browser pairs');
  }
  const trials = Number(args.trials), messages = Number(args.messages);
  const connectDeadline = Number(args['connect-deadline-ms']), deliveryDeadline = Number(args['delivery-deadline-ms']);
  const output = resolve(args.out), logs = output.replace(/\.json$/, '') + '-logs';
  await mkdir(logs, { recursive: true });

  const report = { schema: 1, label: args.label, startedAt: new Date().toISOString(),
    host: { platform: platform(), arch: arch(), kernel: release(), node: process.version },
    network: 'loopback only: relay on 127.0.0.1, iceServers []',
    settings: { trials, messagesPerDirection: messages, connectDeadlineMs: connectDeadline, deliveryDeadlineMs: deliveryDeadline },
    browser: args.package ? args.browser : null, browserVersion: null, engines: {}, trials: [], summary: {} };
  const web = args.package ? await hostPackage(args.package) : null;
  const browserType = args.package ? (await import('playwright'))[args.browser] : null;

  for (let trialIndex = 0; trialIndex < trials; trialIndex++) {
    for (const kinds of pairs) {
      const pair = kinds.join('-'), nonce = randomUUID();
      const ids = [`a-${nonce}`, `z-${nonce}`], room = `bench-${nonce}`;
      const trial = { pair, index: trialIndex, steps: Object.fromEntries(STEPS.map(step => [step, { status: 'not-run' }])) };
      report.trials.push(trial);
      const relay = await startRelay();
      const config = { iceServers: [], aoiRange: 100, signaling: { mode: 'nostr', nostr: {
        relays: [relay.url], inviteSalt: 'connect-bench', inviteCode: nonce } } };
      const clients = [];
      let generation = 0;
      const make = async index => {
        const name = `${pair}-t${trialIndex}-p${index}-g${generation++}`;
        const client = kinds[index] === 'native' ? await nativeClient(resolve(args.native), logs, name)
          : await browserClient(browserType, web.url, logs, name, { trace: false });
        if (client.browserVersion) report.browserVersion = client.browserVersion;
        const info = await client.info();
        report.engines[kinds[index]] ??= { version: info.version, commit: info.commit, dirty: info.dirty, profile: info.profile };
        await client.command({ op: 'init', node: ids[index], config });
        return client;
      };
      const marks = async () => Promise.all(clients.map(async client => (await client.events()).length));
      const connected = (from, who) => until(() => clients[who].events(), events => events.slice(from[who]).some(event =>
        event.kind === 'connected' && event.sender === ids[1 - who] && event.room === room),
      connectDeadline, `${pair} peer ${who} connected`);
      const bothConnected = async from => {
        const started = performance.now();
        await Promise.all([connected(from, 0), connected(from, 1)]);
        return performance.now() - started;
      };
      let label = 0;
      const exchange = async () => {
        const from = await marks(), tag = `bench:${nonce}:${label++}`, expected = [[], []];
        for (let index = 0; index < messages; index++) {
          for (let sender = 0; sender < 2; sender++) {
            const data = Array.from(Buffer.concat([Buffer.from(`${tag}:${sender}:${index}:`), Buffer.from([0, 128, 255])]));
            expected[1 - sender].push(JSON.stringify(data));
            await clients[sender].command({ op: 'send', room, target: ids[1 - sender], data });
          }
        }
        const started = performance.now();
        const received = who => until(() => clients[who].events(), events => events.slice(from[who])
          .filter(event => event.kind === 'raw' && Buffer.from(event.data).toString().startsWith(tag)).length >= messages,
        deliveryDeadline, `${pair} peer ${who} received ${messages} messages`);
        const got = await Promise.all([received(0), received(1)]);
        for (let who = 0; who < 2; who++) {
          const actual = got[who].slice(from[who]).filter(event => event.kind === 'raw' &&
            Buffer.from(event.data).toString().startsWith(tag));
          assert.deepEqual(actual.map(event => JSON.stringify(event.data)), expected[who], `${pair} peer ${who}: exact bytes, order, no duplicates`);
          assert(actual.every(event => event.sender === ids[1 - who] && event.room === room), `${pair} peer ${who}: sender and room`);
        }
        return { ms: performance.now() - started, messages: messages * 2 };
      };
      const step = async (name, action) => {
        const started = performance.now();
        try { trial.steps[name] = { status: 'pass', ...await action() }; }
        catch (error) {
          trial.steps[name] = { status: 'fail', elapsedMs: performance.now() - started, error: String(error.message || error) };
          throw error;
        }
      };
      try {
        clients[0] = await make(0); clients[1] = await make(1);
        await step('first-connect', async () => {
          const from = await marks();
          await Promise.all(clients.map(client => client.command({ op: 'join', room })));
          return { ms: await bothConnected(from) };
        });
        await step('exchange', exchange);
        await step('rejoin', async () => {
          const from = await marks();
          await clients[1].command({ op: 'leave', room });
          await until(() => clients[0].events(), events => events.slice(from[0]).some(event =>
            event.kind === 'disconnected' && event.sender === ids[1] && event.room === room),
          connectDeadline, `${pair} leave observed`);
          const again = await marks();
          await clients[1].command({ op: 'join', room });
          return { ms: await bothConnected(again) };
        });
        await step('rejoin-exchange', exchange);
        await step('restart', async () => {
          await clients[1].close();
          clients[1] = await make(1);
          const again = [(await clients[0].events()).length, 0];
          await clients[1].command({ op: 'join', room });
          return { ms: await bothConnected(again) };
        });
        await step('restart-exchange', exchange);
        await step('crash-detect', async () => {
          const from = await marks();
          await clients[1].close();
          const started = performance.now();
          await until(() => clients[0].events(), events => events.slice(from[0]).some(event =>
            event.kind === 'disconnected' && event.sender === ids[1] && event.room === room),
          connectDeadline, `${pair} crashed peer detected`);
          return { ms: performance.now() - started };
        });
      } catch (error) {
        trial.error = String(error.message || error);
      } finally {
        for (const client of clients) await client?.close().catch(() => {});
        await relay.close();
      }
      const failed = STEPS.find(name => trial.steps[name].status === 'fail');
      console.log(`${pair} #${trialIndex}: ${failed ? `FAIL at ${failed}: ${trial.error}` : 'PASS'} ` +
        STEPS.filter(name => trial.steps[name].ms !== undefined)
          .map(name => `${name}=${Math.round(trial.steps[name].ms)}ms`).join(' '));
    }
  }
  if (web) await web.close();
  report.finishedAt = new Date().toISOString();
  report.summary = summarize(report.trials);
  await mkdir(dirname(output), { recursive: true });
  await writeFile(output, JSON.stringify(report, null, 2) + '\n');
  await writeFile(output.replace(/\.json$/, '.md'), markdown(report));
  process.stdout.write(markdown(report));
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) await main();
