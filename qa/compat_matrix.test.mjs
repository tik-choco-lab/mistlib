import assert from 'node:assert/strict';
import { test } from 'node:test';
import { pairResult, rejoinDelay } from './compat_matrix.mjs';

test('a required pair gates failures, blocked steps and incomplete trials', () => {
  const trials = [{ index: 0, steps: {
    first: { status: 'passed', connectMs: 212 },
    messages: { status: 'failed', error: 'exact bytes, order, no duplicates' },
    broadcast: { status: 'not-run', reason: 'blocked by messages' },
  } }, { index: 1, steps: {} }];
  const steps = ['first', 'messages', 'broadcast'];
  const result = pairResult(trials, steps, 3, 'pass', null);
  assert.equal(result.gateFailed, true);
  assert.equal(result.outcomes.first.passed, 1);
  assert.equal(result.outcomes.first.ms.connectMs.p50, 212);
  assert.equal(result.outcomes.messages.failed, 1);
  assert.equal(result.outcomes.messages.notRun, 2);
  assert.equal(result.reasons.messages[0].reason, 'exact bytes, order, no duplicates');
  assert.equal(result.outcomes.broadcast.notRun, 3);
  assert.equal(result.reasons.broadcast[0].reason, 'blocked by messages');
  assert.equal(pairResult(trials, steps, 3, 'measure', null).gateFailed, false);
  assert.equal(pairResult([], steps, 3, 'pass', 'unavailable').gateFailed, false);
  assert.equal(pairResult(trials.slice(0, 1), ['first'], 1, 'pass', null).gateFailed, false);
});

test('rejoin delay is counted apart from pass counts', () => {
  const trials = [
    { steps: { rejoin: { status: 'passed', deliveryMs: 8706.4 } } },
    { steps: { rejoin: { status: 'passed', deliveryMs: 55 } } },
    { steps: { rejoin: { status: 'failed', error: 'timeout' } } },
  ];
  assert.deepEqual(rejoinDelay(trials), { thresholdMs: 5000, samples: [8706, 55], delayed: 1, maxMs: 8706 });
  assert.equal(pairResult(trials, ['rejoin'], 3, 'measure', null).rejoinDelay.delayed, 1);
  const restart = [{ steps: { restart: { status: 'passed', deliveryMs: 8913 } } }];
  assert.deepEqual(pairResult(restart, ['restart'], 1, 'measure', null).reconnectDelays.restart.samples, [8913]);
});

