import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { test } from 'node:test';
import { buildMismatch, caseResult, trialFailure } from './compat_restart.mjs';

const stream = { received: 9, outOfOrder: 0, duplicates: 0, lost: 2 };
const streams = Object.fromEntries(['a>b', 'a>c', 'b>a', 'b>c', 'c>a', 'c>b'].map(name => [name, stream]));
const good = { index: 0, abConnectedMs: 50, bcConnectedMs: 70, streams };

test('a trial needs both direct links and clean streams; losses are only recorded', () => {
  assert.equal(trialFailure(good), null);
  assert.equal(trialFailure({ ...good, error: 'deadline exceeded' }), 'deadline exceeded');
  assert.match(trialFailure({ ...good, bcConnectedMs: undefined }), /reconnection/);
  assert.match(trialFailure({ ...good, streams: {} }), /incomplete/);
  for (const bad of [{ outOfOrder: 1 }, { duplicates: 1 }, { received: 0 }]) {
    assert.match(trialFailure({ ...good, streams: { ...streams, 'c>b': { ...stream, ...bad } } }), /c>b/);
  }
});

test('only required cases gate, and missing trials do not pass', () => {
  const failed = { index: 1, error: 'deadline exceeded' };
  assert.equal(caseResult([good, good], 2, 'pass').gateFailed, false);
  assert.equal(caseResult([good, failed], 2, 'pass').gateFailed, true);
  assert.equal(caseResult([good], 2, 'pass').gateFailed, true);
  const measured = caseResult([good, failed], 2, 'measure');
  assert.equal(measured.gateFailed, false);
  assert.deepEqual([measured.passed, measured.reconnectMs, measured.failures.length], [1, [70], 1]);
});

test('every peer must have loaded the intended build', () => {
  const pin = { tag: 'v1.0.0', commit: 'old' };
  const old = { version: '1.0.0', commit: 'old' }, dev = { version: '1.1.0', commit: 'new' };
  const builds = { a: old, b: dev, c: old, 'b-restarted': dev };
  assert.equal(buildMismatch({ builds }, ['a', 'c'], pin, 'new'), null);
  assert.match(buildMismatch({ builds }, ['a'], pin, 'new'), /^c loaded/);
  assert.match(buildMismatch({ builds: { ...builds, 'b-restarted': old } }, ['a', 'c'], pin, 'new'), /^b-restarted/);
  assert.match(buildMismatch({ builds: { a: old, b: dev, c: old } }, ['a', 'c'], pin, 'new'), /did not report/);
  assert.equal(buildMismatch({ error: 'x', builds: { a: old, b: dev, c: old } }, ['a', 'c'], pin, 'new'), null);
});

test('develop and the newest release are required, and every slot is pinned', async () => {
  const load = async name => JSON.parse(await readFile(new URL(`./compat/${name}.json`, import.meta.url), 'utf8'));
  const [{ restart }, manifest] = await Promise.all([load('expectations'), load('baselines')]);
  assert.deepEqual(Object.keys(restart).filter(slot => restart[slot].expect === 'pass'), ['dev-dev', 'previous-release']);
  const pins = { ...manifest.slots, ...manifest.restartSlots };
  for (const slot of Object.keys(restart)) assert(slot === 'dev-dev' || pins[slot], slot);
});
