import test from 'node:test';
import assert from 'node:assert/strict';
import { setTimeout as delay } from 'node:timers/promises';
import { createHash } from 'node:crypto';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { cells, deepMerge, parseSize, deadlineMs, profiles, prepare, main } from './storage_bench.mjs';

const library = process.platform === 'win32' ? 'mistlib.dll' : process.platform === 'darwin' ? 'libmistlib.dylib' : 'libmistlib.so';

test('matrix has eight fresh directed attempts per quick repetition and deterministic seeds', () => {
  const plan = cells({ repeat: '2' });
  assert.equal(plan.length, 16);
  assert.deepEqual(plan, cells({ pair: 'all', repeat: '2' }));
  assert(!plan.some(c => c.pair === 'native-native'));
  assert.deepEqual(plan, cells({ repeat: '2' }));
  assert.equal(new Set(plan.map(c => c.seed)).size, 16);
  assert.deepEqual(plan.filter(c => c.pair === 'chromium-firefox').map(c => c.direction),
    ['chromium->firefox', 'firefox->chromium', 'chromium->firefox', 'firefox->chromium']);
  assert.equal(cells({ pair: 'browser-native', browser: 'firefox' })[0].direction, 'firefox->native');
  assert.equal(cells({ pair: 'native-browser', browser: 'firefox' })[0].direction, 'native->firefox');
  assert.equal(cells({ pair: 'chromium-chromium', direction: 'reverse', seed: '123', repetition: '2' })[0].seed, 123);
});

test('webkit can be selected as the mixed browser or an explicit pair, without touching the default matrix', () => {
  assert.equal(cells({ pair: 'browser-native', browser: 'webkit' })[0].direction, 'webkit->native');
  assert.equal(cells({ pair: 'native-browser', browser: 'webkit' })[0].direction, 'native->webkit');
  assert.deepEqual(cells({ pair: 'chromium-webkit' }).map(c => c.direction), ['chromium->webkit', 'webkit->chromium']);
  assert.deepEqual(cells({ pair: 'webkit-webkit', direction: 'forward' }).map(c => c.kinds), [['webkit', 'webkit']]);
  assert.throws(() => cells({ pair: 'browser-native', browser: 'safari' }), /unsupported mixed browser/);
  assert(!cells({}).some(c => c.kinds.includes('webkit')), 'default matrix is unchanged');
  assert.equal(cells({}).length, 8);
});

test('native-native is explicit, one direction per repetition, and can be combined with other pairs', () => {
  const args = { pair: 'native-native', size: '4MiB', repeat: '3', seed: '123', repetition: '2' };
  const plan = cells(args);
  assert.deepEqual(plan, [0, 1, 2].map(r => ({ pair: 'native-native', direction: 'native->native',
    order: 'forward', kinds: ['native', 'native'], profile: 'clean', size: 4194304,
    seed: 123 + r * 100003, repetition: 2 + r })));
  assert.deepEqual(cells({ ...args, direction: 'both' }), plan);
  assert.deepEqual(cells({ ...args, direction: 'forward' }), plan);
  assert.throws(() => cells({ ...args, direction: 'reverse' }), /no matching directed transfers/);
  assert.deepEqual(cells({ pair: 'native-native,browser-native', browser: 'firefox' }).map(c => c.direction),
    ['native->native', 'firefox->native']);
});

test('native-only preparation accepts a native artifact without a WASM package', async t => {
  const directory = await mkdtemp(join(tmpdir(), 'qa-storage-artifacts-'));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const native = join(directory, library);
  const args = { 'no-build': true, artifacts: directory, pair: 'native-native' };
  await assert.rejects(prepare(args), /missing built artifact/);
  await writeFile(native, 'native fixture');
  assert.deepEqual(await prepare(args), { native, pkg: null });
  for (const pair of ['all', 'native-browser', 'native-native,firefox-firefox']) {
    await assert.rejects(prepare({ ...args, pair }), /missing built artifact.*mistlib-wasm/);
  }
});

test('native-only run writes repeated isolated attempts with observed links and existing metrics', async t => {
  const directory = await mkdtemp(join(tmpdir(), 'qa-storage-native-unit-'));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const native = join(directory, library), out = join(directory, 'rows.jsonl');
  await writeFile(native, 'native fixture');
  // Fake the native processes and signaling sockets, not the attempt loop,
  // artifact checks, telemetry aggregation, or output lifecycle.
  const clients = [], relays = [];
  await main(['--pair', 'native-native', '--repeat', '2', '--size', '4MiB',
    '--no-build', '--artifacts', directory, '--out', out], {
    gitIdentity: () => ({ rev: 'fixture', dirty: false }),
    async startRelay() {
      const relay = { url: `ws://fixture-${relays.length}`, closed: false, async close() { this.closed = true; } };
      relays.push(relay);
      return relay;
    },
    async nativeClient(binary, logDirectory, name) {
      assert.equal(binary, native);
      const client = { logDirectory, name, closed: false };
      clients.push(client);
      let peer, rx, baseline;
      const events = [];
      const sample = (bytes, link) => ({ t: Date.now(), nodes: [{ id: peer, link },
        { id: 'unrelated', link: 'webrtc' }], storage: { acceptedBytes: bytes, duplicateBytes: 0 } });
      return {
        async info() { return { version: 'fixture' }; },
        async events() { return events; },
        async command(c) {
          switch (c.op) {
            case 'init':
              client.node = c.node;
              rx = c.node.startsWith('z-');
              peer = (rx ? 'a-' : 'z-') + c.node.slice(2);
              break;
            case 'join': events.push({ kind: 'connected', sender: peer, room: c.room }); break;
            case 'position': events.push({ kind: 'aoi', room: c.room,
              data: [...Buffer.from(JSON.stringify([{ id: peer }]))] }); break;
            case 'control-config': break;
            case 'store-generated': return { cid: String(c.seed), size: c.size, sha256: String(c.seed) };
            case 'telemetry-start': baseline = sample(0, clients.length === 4 && rx ? undefined : 'iceQuic'); break;
            case 'get-bench':
              await delay(20);
              return { ...c.expected, completionMs: 20, getMs: 19, verifyMs: 1,
                controlSamples: 1, controlTimeouts: 0, controlCensored: 0, controlRttP50Ms: 2, controlRttP95Ms: 2 };
            // Simulate a link change and missing stats in the second attempt;
            // observation is not a gate.
            case 'telemetry-stop': return [baseline, sample(rx ? 4194304 : 0,
              clients.length === 4 ? (rx ? undefined : 'webrtc') : 'iceQuic')];
            default: throw new Error('unexpected command ' + c.op);
          }
        },
        async close() {
          await writeFile(join(logDirectory, `${name}.log`), 'fixture log');
          client.closed = true;
        },
      };
    },
  });
  const rows = (await readFile(out, 'utf8')).trim().split('\n').map(JSON.parse);
  assert.equal(rows.length, 2);
  assert.equal(clients.length, 4);
  assert.equal(new Set(clients.map(client => client.node)).size, 4);
  assert.equal(new Set(clients.map(client => client.logDirectory)).size, 2);
  assert(clients.every(client => client.closed));
  assert.equal(relays.length, 2);
  assert(relays.every(relay => relay.closed));
  assert.equal(new Set(rows.map(row => row.id)).size, 2);
  assert.equal(new Set(rows.map(row => row.seed)).size, 2);
  assert.deepEqual(rows.map(row => row.linkTypes), [
    { tx: ['iceQuic'], rx: ['iceQuic'] }, { tx: ['iceQuic', 'webrtc'], rx: [] },
  ]);
  for (const row of rows) {
    assert.equal(row.success, true);
    assert.equal(row.browser, null);
    assert.deepEqual(row.browserVersions, [null, null]);
    assert.deepEqual(row.artifactHashes, { native: createHash('sha256').update('native fixture').digest('hex'), wasm: null, js: null });
    assert.equal(row.verifiedBytes, 4194304);
    assert.equal(row.goodputBps, 1677721600);
    assert.equal(row.controlRttP95Ms, 2);
    assert.equal(row.partialBytes, 4194304);
    assert.equal(row.duplicateBytes, 0);
    assert.equal(row.metricsComplete, true);
    const series = JSON.parse(await readFile(row.seriesPath, 'utf8'));
    assert.equal(series.id, row.id);
    assert.equal(series.series.at(-1).rx.storage.acceptedBytes, 4194304);
    assert.equal(row.artifacts.length, 2);
    for (const log of row.artifacts) assert.equal(await readFile(log, 'utf8'), 'fixture log');
  }
});

test('sizes, selection, seeds and serialization deadlines are validated', () => {
  assert.equal(parseSize('32MiB'), 33554432);
  assert.equal(parseSize('1.5KiB'), 1536);
  for (const invalid of ['0', '-1', 'a', '1.1B']) assert.throws(() => parseSize(invalid));
  for (const invalid of [{ pair: 'no' }, { repeat: '0' }, { seed: '0' }, { profile: 'no' }, { direction: 'up' }]) {
    assert.throws(() => cells(invalid));
  }
  assert.equal(deadlineMs(parseSize('4MiB'), profiles.clean), 90000);
  assert.equal(deadlineMs(parseSize('32MiB'), profiles.wan150), 835306.368);
});

test('nested overrides reach the complete config without mutating the baseline', () => {
  const base = { signaling: { mode: 'nostr', nostr: { relays: ['local'], inviteCode: 'unique' } } };
  const config = deepMerge(base, { signaling: { nostr: { relays: ['override'] } }, experimental: { enabled: true } });
  assert.deepEqual(config.signaling.nostr, { relays: ['override'], inviteCode: 'unique' });
  assert.equal(config.experimental.enabled, true);
  assert.equal(base.signaling.nostr.relays[0], 'local');
  for (const override of [null, [], JSON.parse('{"__proto__":{"bad":true}}')]) {
    assert.throws(() => deepMerge(base, override));
  }
});
