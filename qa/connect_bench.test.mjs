import assert from 'node:assert/strict';
import test from 'node:test';
import { STEPS, markdown, percentile, summarize } from './connect_bench.mjs';

const trial = (pair, statuses) => ({ pair, steps: Object.fromEntries(STEPS.map((step, index) =>
  [step, statuses[index] === undefined ? { status: 'not-run' } : statuses[index]])) });

test('percentile uses nearest rank', () => {
  assert.equal(percentile([], 0.5), null);
  assert.equal(percentile([30, 10, 20], 0.5), 20);
  assert.equal(percentile([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 0.95), 10);
});

test('failures count as attempts, later steps as not run', () => {
  const pass = ms => ({ status: 'pass', ms });
  const summary = summarize([
    trial('native-native', STEPS.map((_, i) => pass(100 + i))),
    trial('native-native', [pass(300), pass(5), { status: 'fail', error: 'x' }]),
  ])['native-native'];
  assert.deepEqual(summary['first-connect'], { attempted: 2, passed: 2, notRun: 0, successRate: 1,
    p50Ms: 100, p95Ms: 300, maxMs: 300 });
  assert.equal(summary.rejoin.attempted, 2);
  assert.equal(summary.rejoin.passed, 1);
  assert.equal(summary.rejoin.successRate, 0.5);
  assert.equal(summary['rejoin-exchange'].attempted, 1);
  assert.equal(summary['rejoin-exchange'].notRun, 1);
  // A step that never ran anywhere has no rate rather than 0%.
  const empty = summarize([trial('browser-browser', [{ status: 'fail', error: 'x' }])])['browser-browser'];
  assert.equal(empty.exchange.successRate, null);
  assert.equal(empty.exchange.p50Ms, null);
});

test('markdown lists engines and every step', () => {
  const report = { startedAt: 'now', host: { platform: 'linux', arch: 'x64', node: 'v22' }, browser: null,
    engines: { native: { version: '1.2.3', commit: 'abcdef0123', dirty: false } },
    summary: summarize([trial('native-native', [{ status: 'pass', ms: 12.4 }])]) };
  const text = markdown(report);
  assert.match(text, /native 1\.2\.3 \(abcdef0\)/);
  assert.match(text, /\| native-native \| first-connect \| 1 \/ 1 \| 0 \| 12 \| 12 \| 12 \|/);
  assert.equal(text.split('\n').filter(line => line.startsWith('| native-native')).length, STEPS.length);
});
