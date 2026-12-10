import { test } from 'node:test';
import assert from 'node:assert/strict';
import { percentile, distribution, summarize, formatSummary } from './connect_eval_summary.mjs';

test('nearest-rank percentile', () => {
  assert.equal(percentile([], 50), null);
  assert.equal(percentile([5], 90), 5);
  assert.equal(percentile([4, 1, 3, 2], 50), 2);
  assert.equal(percentile([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 90), 9);
  assert.equal(percentile([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 100), 10);
});

test('empty distribution has no fabricated values', () => {
  assert.deepEqual(distribution([]), { n: 0, min: null, p50: null, p90: null, max: null, mean: null });
});

test('summary separates failures and not-run from timings', () => {
  const trials = [
    { steps: { first: { status: 'passed', connectMs: 100 }, rejoin: { status: 'passed', connectMs: 50 } } },
    { steps: { first: { status: 'failed', connectMs: 30000, error: 'deadline' },
      rejoin: { status: 'not-run', reason: 'blocked by first' } } },
    { steps: { first: { status: 'passed', connectMs: 300 }, rejoin: { status: 'not-run', reason: 'excluded' } } },
  ];
  const summary = summarize(trials, ['first', 'rejoin', 'restart']);
  assert.deepEqual(summary.first, { attempted: 3, passed: 2, failed: 1, notRun: 0, successRate: 2 / 3,
    ms: { connectMs: { n: 2, min: 100, p50: 100, p90: 300, max: 300, mean: 200 } } });
  assert.equal(summary.rejoin.attempted, 1);
  assert.equal(summary.rejoin.notRun, 2);
  assert.equal(summary.rejoin.successRate, 1);
  assert.deepEqual(summary.restart, { attempted: 0, passed: 0, failed: 0, notRun: 0, successRate: null, ms: {} });
  assert.match(formatSummary(summary), /first\s+2\/3/);
});
