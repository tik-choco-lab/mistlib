import test from 'node:test';
import assert from 'node:assert/strict';
import { checkStream } from './room_order_check.mjs';

const sent = count => Array.from({ length: count }, (_, n) => ({ n, at: n * 10 }));

test('a clean stream has nothing to report', () => {
  assert.deepEqual(checkStream([0, 1, 2], sent(3)), { due: 3, received: 3, outOfOrder: 0, duplicates: 0,
    lost: 0, lostBeforeFirst: 0, firstDue: 0, firstReceived: 0 });
});

test('inversions, duplicates and losses are counted apart', () => {
  const result = checkStream([1, 3, 2, 3, 5], sent(7));
  assert.deepEqual([result.outOfOrder, result.duplicates], [1, 1]);
  assert.deepEqual([result.lost, result.lostBeforeFirst], [3, 1]); // 0, 4, 6; only 0 precedes the first
});

test('a stream that starts too late counts the skipped messages sent since the restart', () => {
  const result = checkStream([6, 7], sent(8), 30);
  assert.deepEqual([result.due, result.lost, result.lostBeforeFirst, result.firstDue], [5, 3, 3, 3]);
  assert.equal(checkStream([], sent(8), 30).lost, 5);
});
