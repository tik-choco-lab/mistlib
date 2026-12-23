// received: numbers in arrival order; accepted: [{ n, at }] sends the library took, in send order.
// lost: accepted at or after `since` and never received, however early in the stream it falls. A
// stream that starts at the wrong message therefore shows up here, not only a hole inside it.
export function checkStream(received, accepted, since = 0) {
  const seen = new Set();
  let outOfOrder = 0, duplicates = 0, highest = -1;
  for (const n of received) {
    if (seen.has(n)) duplicates++;
    else if (n < highest) outOfOrder++;
    seen.add(n);
    highest = Math.max(highest, n);
  }
  const due = accepted.filter(({ at }) => at >= since);
  const missing = due.filter(({ n }) => !seen.has(n)).map(({ n }) => n);
  const first = received.length ? Math.min(...seen) : null;
  return {
    due: due.length, received: seen.size, outOfOrder, duplicates, lost: missing.length,
    lostBeforeFirst: first === null ? missing.length : missing.filter(n => n < first).length,
    firstDue: due[0]?.n ?? null, firstReceived: received[0] ?? null,
  };
}
